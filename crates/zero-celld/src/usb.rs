//! Minimal Linux usbfs transport for the QDC507 AT interface.
//!
//! The module exposes the AT command channel as a vendor-specific bulk
//! interface, not necessarily as a tty.  DJOneHub (the field-proven
//! reference implementation) opens the interface directly and selects
//! it from the USB descriptor layout:
//!
//!   * 2c7c:0125  [diag, serial, serial, serial]          -> interface 2
//!   * 2ca3:4006  [ECM/RNDIS/MBIM, NCM, diag, serial x3]  -> interface 4
//!
//! This module deliberately uses only libc + sysfs; it adds no crates and
//! never writes module configuration.  If the kernel serial driver already
//! owns the interface, `claim` reports EBUSY and the caller falls back to
//! the tty path.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use crate::at::{AtPort, ReadError};

pub const VID_QUECTEL: u16 = 0x2c7c;
pub const PID_QDC507: u16 = 0x0125;
pub const VID_FACTORY: u16 = 0x2ca3;
pub const PID_FACTORY: u16 = 0x4006;

fn known_id(vid: u16, pid: u16) -> bool {
    (vid == VID_QUECTEL && pid == PID_QDC507) || (vid == VID_FACTORY && pid == PID_FACTORY)
}

#[derive(Clone, Debug)]
pub struct UsbDevice {
    pub sysfs: PathBuf,
    pub node: PathBuf,
    pub vid: u16,
    pub pid: u16,
    pub busnum: u32,
    pub devnum: u32,
    pub config_value: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub attributes: u8,
    pub max_packet: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub interfaces: Vec<Interface>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtSelection {
    pub number: u8,
    pub alternate: u8,
    pub ep_in: u8,
    pub ep_out: u8,
}

#[derive(Clone, Debug)]
pub struct AtPath {
    pub device: UsbDevice,
    pub selection: AtSelection,
    /// tty node for the same interface, when the kernel serial driver
    /// has bound it (option/usb_wwan or cdc_acm).
    pub tty: Option<PathBuf>,
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let s = fs::read_to_string(path).ok()?;
    u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

fn read_hex_u8(path: &Path) -> Option<u8> {
    let s = fs::read_to_string(path).ok()?;
    u8::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

fn read_dec_u8(path: &Path) -> Option<u8> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Enumerate QDC507 USB devices from sysfs (hubs and nested ports included:
/// every device entry is inspected, interface entries contain ':' and are
/// skipped).
pub fn find_devices() -> Vec<UsbDevice> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.contains(':') {
            continue;
        }
        let sysfs = entry.path();
        let Some(vid) = read_hex_u16(&sysfs.join("idVendor")) else {
            continue;
        };
        let Some(pid) = read_hex_u16(&sysfs.join("idProduct")) else {
            continue;
        };
        if !known_id(vid, pid) {
            continue;
        }
        let Some(busnum) = read_u32(&sysfs.join("busnum")) else {
            continue;
        };
        let Some(devnum) = read_u32(&sysfs.join("devnum")) else {
            continue;
        };
        let config_value = read_dec_u8(&sysfs.join("bConfigurationValue")).unwrap_or(1);
        let node = PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", busnum, devnum));
        out.push(UsbDevice {
            sysfs,
            node,
            vid,
            pid,
            busnum,
            devnum,
            config_value,
        });
    }
    out
}

fn u16_at(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

/// Parse the raw descriptor blob exported at `<sysfs>/descriptors`.
///
/// The blob starts with a configuration descriptor; a non-zero
/// `wTotalLength` bounds each configuration.  Interface and endpoint
/// descriptors are consumed in order.  Class-specific descriptors are
/// skipped by their own bLength.
pub fn parse_descriptors(data: &[u8]) -> Result<Vec<Configuration>, String> {
    let mut configs = Vec::new();
    let mut off = 0usize;
    // Some kernels export the device descriptor before the configuration.
    if data.len() >= 18 && data[0] == 18 && data[1] == 1 {
        off = 18;
    }
    while off + 9 <= data.len() {
        let blen = data[off] as usize;
        let btype = data[off + 1];
        if blen < 2 || off + blen > data.len() {
            return Err(format!("bad descriptor at offset {}", off));
        }
        if btype != 2 {
            return Err(format!("expected configuration descriptor at {}", off));
        }
        if blen < 9 {
            return Err("short configuration descriptor".into());
        }
        let total = u16_at(data, off + 2) as usize;
        if total < blen || off + total > data.len() {
            return Err("invalid configuration wTotalLength".into());
        }
        let value = data[off + 5];
        let mut interfaces: Vec<Interface> = Vec::new();
        let mut pos = off + blen;
        let end = off + total;
        let mut current: Option<usize> = None;
        while pos + 2 <= end {
            let len = data[pos] as usize;
            let ty = data[pos + 1];
            if len < 2 || pos + len > end {
                return Err(format!("bad sub-descriptor at {}", pos));
            }
            match ty {
                4 if len >= 9 => {
                    interfaces.push(Interface {
                        number: data[pos + 2],
                        alternate: data[pos + 3],
                        class: data[pos + 5],
                        subclass: data[pos + 6],
                        protocol: data[pos + 7],
                        endpoints: Vec::new(),
                    });
                    current = Some(interfaces.len() - 1);
                }
                5 if len >= 7 => {
                    let ep = Endpoint {
                        address: data[pos + 2],
                        attributes: data[pos + 3],
                        max_packet: u16_at(data, pos + 4),
                    };
                    if let Some(i) = current {
                        interfaces[i].endpoints.push(ep);
                    }
                }
                _ => {}
            }
            pos += len;
        }
        configs.push(Configuration { value, interfaces });
        off += total;
    }
    if configs.is_empty() {
        return Err("no configuration descriptor".into());
    }
    Ok(configs)
}

fn parse_sysfs_interfaces(sysfs: &Path) -> Result<Configuration, String> {
    let mut interfaces = Vec::new();
    let entries = fs::read_dir(sysfs).map_err(|e| format!("read {}: {}", sysfs.display(), e))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.contains(':') {
            continue;
        }
        let dir = entry.path();
        let Some(number) = read_hex_u8(&dir.join("bInterfaceNumber")) else {
            continue;
        };
        let alternate = read_hex_u8(&dir.join("bAlternateSetting")).unwrap_or(0);
        let class = read_hex_u8(&dir.join("bInterfaceClass")).unwrap_or(0);
        let subclass = read_hex_u8(&dir.join("bInterfaceSubClass")).unwrap_or(0);
        let protocol = read_hex_u8(&dir.join("bInterfaceProtocol")).unwrap_or(0);
        let mut endpoints = Vec::new();
        if let Ok(eps) = fs::read_dir(&dir) {
            for ep in eps.flatten() {
                let epname = ep.file_name().to_string_lossy().to_string();
                if !epname.starts_with("ep_") {
                    continue;
                }
                let address = read_hex_u8(&ep.path().join("bEndpointAddress")).unwrap_or(0);
                let attributes = read_hex_u8(&ep.path().join("bmAttributes")).unwrap_or(0);
                let max_packet = read_hex_u16(&ep.path().join("wMaxPacketSize")).unwrap_or(0);
                endpoints.push(Endpoint {
                    address,
                    attributes,
                    max_packet,
                });
            }
        }
        interfaces.push(Interface {
            number,
            alternate,
            class,
            subclass,
            protocol,
            endpoints,
        });
    }
    if interfaces.is_empty() {
        return Err("no sysfs interfaces".into());
    }
    Ok(Configuration {
        value: 0,
        interfaces,
    })
}

pub fn load_config(dev: &UsbDevice) -> Result<Configuration, String> {
    let raw = fs::read(dev.sysfs.join("descriptors")).ok();
    if let Some(raw) = raw {
        if let Ok(configs) = parse_descriptors(&raw) {
            if let Some(c) = configs.iter().find(|c| c.value == dev.config_value) {
                return Ok(c.clone());
            }
            if let Some(c) = configs.first() {
                return Ok(c.clone());
            }
        }
    }
    parse_sysfs_interfaces(&dev.sysfs)
}

fn signature(i: &Interface) -> (u8, u8, u8) {
    (i.class, i.subclass, i.protocol)
}

fn pick_interface<'a>(
    config: &'a Configuration,
    number: u8,
) -> Option<&'a Interface> {
    let has_bulk = |i: &Interface| i.endpoints.iter().any(|e| e.attributes & 0x03 == 0x02);
    config
        .interfaces
        .iter()
        .filter(|i| i.number == number)
        .find(|i| i.alternate == 0 && has_bulk(i))
        .or_else(|| {
            config
                .interfaces
                .iter()
                .find(|i| i.number == number && has_bulk(i))
        })
        .or_else(|| config.interfaces.iter().find(|i| i.number == number))
}

/// Select the AT interface using the two layouts verified on hardware by
/// DJOneHub.  Any other layout is rejected with the observed signatures so
/// `--probe` can show exactly what the device exposes.
pub fn select_at_interface(config: &Configuration) -> Result<AtSelection, String> {
    let by_num: std::collections::BTreeMap<u8, &Interface> = config
        .interfaces
        .iter()
        .filter(|i| i.alternate == 0)
        .map(|i| (i.number, i))
        .collect();
    let sig = |n: u8| by_num.get(&n).map(|i| signature(i));
    let diag = (0xff, 0xff, 0xff);
    let serial = (0xff, 0x00, 0x00);
    let rndis = (0xe0, 0x01, 0x03);
    let mbim = (0xef, 0x04, 0x01);

    let target = if sig(0) == Some(diag)
        && sig(1) == Some(serial)
        && sig(2) == Some(serial)
        && sig(3) == Some(serial)
    {
        2
    } else if (sig(0) == Some(rndis) || sig(0) == Some(mbim))
        && sig(1) == Some((0x0a, 0x00, 0x00))
        && sig(2) == Some(diag)
        && sig(3) == Some(serial)
        && sig(4) == Some(serial)
        && sig(5) == Some(serial)
    {
        4
    } else {
        let observed = config
            .interfaces
            .iter()
            .filter(|i| i.alternate == 0)
            .map(|i| format!("{}:{:02x}/{:02x}/{:02x}", i.number, i.class, i.subclass, i.protocol))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("unexpected QDC507 interface layout: [{}]", observed));
    };

    let iface = pick_interface(config, target)
        .ok_or_else(|| format!("AT interface {} missing", target))?;
    let bulk: Vec<&Endpoint> = iface
        .endpoints
        .iter()
        .filter(|e| e.attributes & 0x03 == 0x02)
        .collect();
    let ep_in = bulk
        .iter()
        .find(|e| e.address & 0x80 != 0)
        .map(|e| e.address);
    let ep_out = bulk
        .iter()
        .find(|e| e.address & 0x80 == 0)
        .map(|e| e.address);
    match (ep_in, ep_out) {
        (Some(ep_in), Some(ep_out)) if bulk.len() == 2 => Ok(AtSelection {
            number: iface.number,
            alternate: iface.alternate,
            ep_in,
            ep_out,
        }),
        _ => Err(format!(
            "AT interface {} has no unique bulk IN/OUT pair (got {} bulk endpoints)",
            target,
            bulk.len()
        )),
    }
}

/// Find the tty node whose USB interface number matches the AT interface.
/// This avoids probing DM/DIAG ports that also get a ttyUSB number.
fn find_tty_for_interface(dev: &UsbDevice, number: u8) -> Option<PathBuf> {
    let tty_dir = Path::new("/sys/class/tty");
    let entries = fs::read_dir(tty_dir).ok()?;
    let dev_real = fs::canonicalize(&dev.sysfs).unwrap_or_else(|_| dev.sysfs.clone());
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.starts_with("ttyUSB")
            || name.starts_with("ttyACM")
            || name.starts_with("ttyHS"))
        {
            continue;
        }
        let dev_link = tty_dir.join(&name).join("device");
        let resolved = match fs::canonicalize(&dev_link) {
            Ok(p) => p,
            Err(_) => continue,
        };
        if !resolved.starts_with(&dev_real) {
            continue;
        }
        // Resolved path is normally <interface>/ttyUSBn; sometimes the
        // interface directory itself.  Read bInterfaceNumber from either.
        let mut dir = resolved.as_path();
        let mut found = None;
        for _ in 0..2 {
            if let Some(n) = read_hex_u8(&dir.join("bInterfaceNumber")) {
                found = Some(n);
                break;
            }
            match dir.parent() {
                Some(p) => dir = p,
                None => break,
            }
        }
        if found == Some(number) {
            return Some(PathBuf::from(format!("/dev/{}", name)));
        }
    }
    None
}

/// All AT paths for attached QDC507 devices.  A device with an unexpected
/// layout is reported separately by `probe_report`, not raised here.
pub fn discover_at_paths() -> Vec<AtPath> {
    let mut out = Vec::new();
    for dev in find_devices() {
        let Ok(config) = load_config(&dev) else {
            continue;
        };
        let Ok(selection) = select_at_interface(&config) else {
            continue;
        };
        let tty = find_tty_for_interface(&dev, selection.number);
        out.push(AtPath {
            device: dev,
            selection,
            tty,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// usbfs ioctls
// ---------------------------------------------------------------------------

const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u64 {
    ((dir as u64) << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)
}

#[repr(C)]
struct UsbdevfsBulkTransfer {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut u8,
}

#[repr(C)]
struct UsbdevfsSetInterface {
    interface: u32,
    altsetting: u32,
}

const USBDEVFS_CLAIMINTERFACE: u64 = ioc(IOC_READ, b'U', 15, std::mem::size_of::<u32>());
const USBDEVFS_RELEASEINTERFACE: u64 = ioc(IOC_READ, b'U', 16, std::mem::size_of::<u32>());
const USBDEVFS_CLEAR_HALT: u64 = ioc(IOC_READ, b'U', 21, std::mem::size_of::<u32>());
const USBDEVFS_SETINTERFACE: u64 =
    ioc(IOC_READ | IOC_WRITE, b'U', 4, std::mem::size_of::<UsbdevfsSetInterface>());
const USBDEVFS_BULK: u64 = ioc(
    IOC_READ | IOC_WRITE,
    b'U',
    2,
    std::mem::size_of::<UsbdevfsBulkTransfer>(),
);

const READ_TIMEOUT_MS: u32 = 500;
const WRITE_TIMEOUT_MS: u32 = 1200;
const MAX_STALLS: u32 = 20;

struct UsbInner {
    file: File,
    iface: u32,
    ep_in: u8,
    ep_out: u8,
    node: String,
    stalls: AtomicU32,
}

impl Drop for UsbInner {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::ioctl(self.file.as_raw_fd(), USBDEVFS_RELEASEINTERFACE, &self.iface);
        }
    }
}

pub struct UsbPort {
    inner: Arc<UsbInner>,
}

fn claim(file: &File, iface: u32) -> Result<(), String> {
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &iface) };
    if rc == 0 {
        Ok(())
    } else {
        let e = io::Error::last_os_error();
        let extra = match e.raw_os_error() {
            Some(n) if n == libc::EBUSY => {
                " (interface is owned by a kernel driver; tty fallback will be tried)"
            }
            Some(n) if n == libc::EACCES => " (udev/plugdev/uaccess permission missing)",
            _ => "",
        };
        Err(format!("claim interface {}: {}{}", iface, e, extra))
    }
}

fn set_interface(file: &File, iface: u32, alt: u32) -> Result<(), String> {
    let s = UsbdevfsSetInterface {
        interface: iface,
        altsetting: alt,
    };
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_SETINTERFACE, &s) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "set interface {} alt {}: {}",
            iface,
            alt,
            io::Error::last_os_error()
        ))
    }
}

fn clear_halt(file: &File, ep: u8) {
    let e = ep as u32;
    unsafe {
        let _ = libc::ioctl(file.as_raw_fd(), USBDEVFS_CLEAR_HALT, &e);
    }
}

fn bulk(file: &File, ep: u8, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
    let mut t = UsbdevfsBulkTransfer {
        ep: ep as u32,
        len: buf.len() as u32,
        timeout: timeout_ms,
        data: buf.as_mut_ptr(),
    };
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_BULK, &mut t) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(t.len as usize)
    }
}

impl UsbPort {
    pub fn open(dev: &UsbDevice, sel: AtSelection) -> Result<UsbPort, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(&dev.node)
            .map_err(|e| {
                format!(
                    "open {}{}{}",
                    dev.node.display(),
                    ": ",
                    match e.raw_os_error() {
                        Some(n) if n == libc::EACCES =>
                            format!("{} (udev/plugdev/uaccess permission missing)", e),
                        _ => e.to_string(),
                    }
                )
            })?;
        claim(&file, sel.number as u32)?;
        if sel.alternate != 0 {
            set_interface(&file, sel.number as u32, sel.alternate as u32)?;
        }
        Ok(UsbPort {
            inner: Arc::new(UsbInner {
                file,
                iface: sel.number as u32,
                ep_in: sel.ep_in,
                ep_out: sel.ep_out,
                node: dev.node.display().to_string(),
                stalls: AtomicU32::new(0),
            }),
        })
    }
}

impl AtPort for UsbPort {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        let mut off = 0usize;
        let mut retried = false;
        while off < data.len() {
            let mut chunk = data[off..].to_vec();
            match bulk(&self.inner.file, self.inner.ep_out, &mut chunk, WRITE_TIMEOUT_MS) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "USB bulk wrote 0")),
                Ok(n) => {
                    off += n;
                    self.inner.stalls.store(0, Ordering::Relaxed);
                }
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) && !retried => {
                    clear_halt(&self.inner.file, self.inner.ep_out);
                    retried = true;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ReadError> {
        match bulk(&self.inner.file, self.inner.ep_in, buf, READ_TIMEOUT_MS) {
            Ok(0) => Err(ReadError::NoData),
            Ok(n) => {
                self.inner.stalls.store(0, Ordering::Relaxed);
                Ok(n)
            }
            Err(e) => match e.raw_os_error() {
                Some(n) if n == libc::ETIMEDOUT || n == libc::EAGAIN => Err(ReadError::NoData),
                Some(n) if n == libc::ENODEV || n == libc::ESHUTDOWN || n == libc::ECONNRESET => {
                    Err(ReadError::Dead)
                }
                Some(n) if n == libc::EPIPE => {
                    clear_halt(&self.inner.file, self.inner.ep_in);
                    let stalls = self.inner.stalls.fetch_add(1, Ordering::Relaxed) + 1;
                    if stalls >= MAX_STALLS {
                        Err(ReadError::Dead)
                    } else {
                        Err(ReadError::Stall)
                    }
                }
                _ => Err(ReadError::Other(e)),
            },
        }
    }

    fn try_clone(&self) -> io::Result<Box<dyn AtPort>> {
        Ok(Box::new(UsbPort {
            inner: Arc::clone(&self.inner),
        }))
    }
}

impl UsbPort {
    pub fn describe(&self) -> String {
        format!(
            "usb {} iface {} ep {:02x}/{:02x}",
            self.inner.node,
            self.inner.iface,
            self.inner.ep_out,
            self.inner.ep_in
        )
    }
}

pub struct UsbTransport {
    pub device: UsbDevice,
    pub selection: AtSelection,
}

impl crate::at::AtTransport for UsbTransport {
    fn open(&self) -> Result<(Box<dyn AtPort>, String), String> {
        let port = UsbPort::open(&self.device, self.selection)?;
        let desc = port.describe();
        Ok((Box::new(port), desc))
    }

    fn describe(&self) -> String {
        format!(
            "usb {:04x}:{:04x} iface {}",
            self.device.vid, self.device.pid, self.selection.number
        )
    }
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

pub fn probe_report() -> String {
    let mut out = String::new();
    let devices = find_devices();
    if devices.is_empty() {
        out.push_str("QDC507 USB device: none (2c7c:0125 / 2ca3:4006 not present)\n");
        return out;
    }
    for dev in devices {
        out.push_str(&format!(
            "device {:04x}:{:04x} bus {} dev {} node {}\n",
            dev.vid,
            dev.pid,
            dev.busnum,
            dev.devnum,
            dev.node.display()
        ));
        match fs::metadata(&dev.node) {
            Ok(m) => out.push_str(&format!(
                "  node mode {:o} uid {} gid {}\n",
                m.mode() & 0o7777,
                m.uid(),
                m.gid()
            )),
            Err(e) => out.push_str(&format!("  node inaccessible: {}\n", e)),
        }
        if let Ok(driver) = fs::read_link(dev.sysfs.join("driver")) {
            out.push_str(&format!("  driver: {}\n", driver.display()));
        } else {
            out.push_str("  driver: (none)\n");
        }
        match load_config(&dev) {
            Ok(config) => {
                out.push_str(&format!(
                    "  config {} interfaces {}:\n",
                    config.value,
                    config.interfaces.len()
                ));
                for i in &config.interfaces {
                    out.push_str(&format!(
                        "    iface {} alt {} class {:02x}/{:02x}/{:02x} endpoints {}",
                        i.number,
                        i.alternate,
                        i.class,
                        i.subclass,
                        i.protocol,
                        i.endpoints.len()
                    ));
                    for e in &i.endpoints {
                        out.push_str(&format!(
                            " [ep {:02x} attr {:02x} maxpkt {}]",
                            e.address, e.attributes, e.max_packet
                        ));
                    }
                    out.push('\n');
                }
                match select_at_interface(&config) {
                    Ok(sel) => {
                        out.push_str(&format!(
                            "  -> AT interface {} alt {} bulk out {:02x} in {:02x}\n",
                            sel.number, sel.alternate, sel.ep_out, sel.ep_in
                        ));
                        match find_tty_for_interface(&dev, sel.number) {
                            Some(p) => out.push_str(&format!("  -> tty {}\n", p.display())),
                            None => out.push_str("  -> tty (none: kernel serial driver not bound)\n"),
                        }
                    }
                    Err(e) => out.push_str(&format!("  -> AT selection failed: {}\n", e)),
                }
            }
            Err(e) => out.push_str(&format!("  descriptors unavailable: {}\n", e)),
        }
    }
    out
}

pub fn tty_report() -> String {
    let mut out = String::new();
    if !Path::new("/dev/cell-at").exists() {
        out.push_str("/dev/cell-at: missing\n");
    } else {
        out.push_str("/dev/cell-at: present\n");
    }
    if let Ok(entries) = fs::read_dir("/sys/class/tty") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("ttyUSB")
                || name.starts_with("ttyACM")
                || name.starts_with("ttyHS"))
            {
                continue;
            }
            let path = PathBuf::from(format!("/dev/{}", name));
            let meta = fs::metadata(&path);
            out.push_str(&format!(
                "/dev/{}: {}\n",
                name,
                match meta {
                    Ok(m) => format!("mode {:o}", std::os::unix::fs::PermissionsExt::mode(&m.permissions())),
                    Err(e) => e.to_string(),
                }
            ));
            if let Ok(resolved) = fs::canonicalize(Path::new("/sys/class/tty").join(&name).join("device")) {
                out.push_str(&format!("  sysfs: {}\n", resolved.display()));
            }
        }
    }
    out
}

#[allow(dead_code)]
pub fn ioctl_constants() -> (u64, u64, u64, u64) {
    (
        USBDEVFS_CLAIMINTERFACE,
        USBDEVFS_RELEASEINTERFACE,
        USBDEVFS_CLEAR_HALT,
        USBDEVFS_BULK,
    )
}

#[allow(dead_code)]
pub fn read_fd(file: &File) -> RawFd {
    file.as_raw_fd()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(address: u8) -> Endpoint {
        Endpoint {
            address,
            attributes: 0x02,
            max_packet: 64,
        }
    }

    fn iface(number: u8, class: u8, sub: u8, proto: u8) -> Interface {
        Interface {
            number,
            alternate: 0,
            class,
            subclass: sub,
            protocol: proto,
            endpoints: vec![ep(0x01), ep(0x81)],
        }
    }

    #[test]
    fn selects_target_layout_interface_2() {
        let cfg = Configuration {
            value: 1,
            interfaces: vec![
                iface(0, 0xff, 0xff, 0xff),
                iface(1, 0xff, 0x00, 0x00),
                iface(2, 0xff, 0x00, 0x00),
                iface(3, 0xff, 0x00, 0x00),
            ],
        };
        let sel = select_at_interface(&cfg).unwrap();
        assert_eq!(sel.number, 2);
        assert_eq!(sel.ep_out, 0x01);
        assert_eq!(sel.ep_in, 0x81);
    }

    #[test]
    fn selects_ecm_layout_interface_4() {
        for ecm in [(0xe0, 0x01, 0x03), (0xef, 0x04, 0x01)] {
            let cfg = Configuration {
                value: 1,
                interfaces: vec![
                    iface(0, ecm.0, ecm.1, ecm.2),
                    iface(1, 0x0a, 0x00, 0x00),
                    iface(2, 0xff, 0xff, 0xff),
                    iface(3, 0xff, 0x00, 0x00),
                    iface(4, 0xff, 0x00, 0x00),
                    iface(5, 0xff, 0x00, 0x00),
                ],
            };
            let sel = select_at_interface(&cfg).unwrap();
            assert_eq!(sel.number, 4);
        }
    }

    #[test]
    fn rejects_unknown_layout() {
        let cfg = Configuration {
            value: 1,
            interfaces: vec![iface(0, 0xff, 0xff, 0xff), iface(1, 0xff, 0x00, 0x00)],
        };
        assert!(select_at_interface(&cfg).is_err());
    }

    #[test]
    fn rejects_interface_without_bulk_pair() {
        let mut target = iface(2, 0xff, 0x00, 0x00);
        target.endpoints = vec![ep(0x81)];
        let cfg = Configuration {
            value: 1,
            interfaces: vec![
                iface(0, 0xff, 0xff, 0xff),
                iface(1, 0xff, 0x00, 0x00),
                target,
                iface(3, 0xff, 0x00, 0x00),
            ],
        };
        assert!(select_at_interface(&cfg).is_err());
    }

    fn raw_layout_a() -> Vec<u8> {
        let mut v = Vec::new();
        let ifaces: &[(u8, (u8, u8, u8))] = &[
            (0, (0xff, 0xff, 0xff)),
            (1, (0xff, 0x00, 0x00)),
            (2, (0xff, 0x00, 0x00)),
            (3, (0xff, 0x00, 0x00)),
        ];
        let total = 9 + ifaces.len() * (9 + 7 + 7);
        v.extend_from_slice(&[9, 2, total as u8, (total >> 8) as u8, ifaces.len() as u8, 1, 0, 0x80, 50]);
        for (n, (c, s, p)) in ifaces {
            v.extend_from_slice(&[9, 4, *n, 0, 2, *c, *s, *p, 0]);
            v.extend_from_slice(&[7, 5, 0x01, 0x02, 0x40, 0x00, 0]);
            v.extend_from_slice(&[7, 5, 0x81, 0x02, 0x40, 0x00, 0]);
        }
        v
    }

    #[test]
    fn parses_raw_descriptors() {
        let cfgs = parse_descriptors(&raw_layout_a()).unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].interfaces.len(), 4);
        assert_eq!(cfgs[0].interfaces[2].endpoints.len(), 2);
        assert_eq!(select_at_interface(&cfgs[0]).unwrap().number, 2);
    }

    #[test]
    fn rejects_malformed_descriptors() {
        assert!(parse_descriptors(&[]).is_err());
        assert!(parse_descriptors(&[9, 4, 9, 0, 1, 1, 0, 0, 0]).is_err());
    }

    #[test]
    fn ioctl_numbers_are_aarch64_values() {
        let (claim, release, halt, bulk) = ioctl_constants();
        assert_eq!(claim, 0x8004550F);
        assert_eq!(release, 0x80045510);
        assert_eq!(halt, 0x80045515);
        assert_eq!(bulk, 0xC0185502);
        assert_eq!(std::mem::size_of::<UsbdevfsBulkTransfer>(), 24);
    }
}