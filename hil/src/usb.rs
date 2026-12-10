// SPDX-License-Identifier: MIT OR Apache-2.0
//! A board's USB device as the kernel lists it: where it is, and one request
//! on its control endpoint.
//!
//! # The wedge an ESP32-S3's USB-Serial-JTAG is left in
//!
//! The device answers a `GET_DESCRIPTOR` whose `wLength` has a zero low byte
//! (256, 512, 4096) with no data, and then does not answer the next control
//! request that has no data stage. probe-rs asks for 4096 bytes whenever it
//! opens the probe, so every probe-rs run leaves the device that way. The next
//! open of its serial port then waits out the kernel's 5 s for `cdc_acm`'s
//! control-line request, and the OpenOCD start after that fails reading a string
//! descriptor.
//!
//! One request **with** a data stage puts the endpoint right: measured on two
//! CoreS3, the port opens in 0.04 s after it and in 5.17 s without it. That is
//! [`complete_a_control_read`], and every probe-rs run ends with it.

use std::{
    fs::OpenOptions,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

/// Where the kernel lists USB devices, each under its location (`3-7.1`).
pub(crate) const DEVICES: &str = "/sys/bus/usb/devices";

/// The USB location of the device whose serial is `serial`, among `devices`.
pub(crate) fn location(devices: &Path, serial: &str) -> Result<String, String> {
    let entries = std::fs::read_dir(devices).map_err(|e| format!("cannot list {}: {e}", devices.display()))?;
    let mut found: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| std::fs::read_to_string(e.path().join("serial")).is_ok_and(|s| s.trim() == serial))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    match (found.pop(), found.is_empty()) {
        (Some(location), true) => Ok(location),
        (Some(_), false) => Err(format!("more than one USB device has the serial {serial}")),
        (None, _) => Err(format!("no USB device with the serial {serial} under {}", devices.display())),
    }
}

/// The usbfs node of the device at `location`, from its bus and device number.
fn node(devices: &Path, location: &str) -> Result<PathBuf, String> {
    let number = |name: &str| {
        let file = devices.join(location).join(name);
        let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        text.trim().parse::<u32>().map_err(|e| format!("{}: {e}", file.display()))
    };
    Ok(PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", number("busnum")?, number("devnum")?)))
}

/// usbfs's `struct usbdevfs_ctrltransfer`.
#[repr(C)]
struct ControlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout_ms: u32,
    data: *mut libc::c_void,
}

/// `USBDEVFS_CONTROL`, which is `_IOWR('U', 0, struct usbdevfs_ctrltransfer)`.
const USBDEVFS_CONTROL: libc::c_ulong =
    (3 << 30) | ((size_of::<ControlTransfer>() as libc::c_ulong) << 16) | ((b'U' as libc::c_ulong) << 8);

/// `GET_STATUS` of the device: device to host, standard, two bytes of data.
const GET_STATUS: (u8, u8, u16) = (0x80, 0, 2);

/// How long the device has to answer. It answers at once, or it is not there.
const ANSWER_MS: u32 = 1000;

/// Read the status of the device whose serial is `serial`: a control request
/// with a data stage, which un-wedges its control endpoint (module docs).
///
/// # Errors
/// If the device is not listed, cannot be opened, or does not answer.
pub(crate) fn complete_a_control_read(serial: &str) -> Result<(), String> {
    let devices = Path::new(DEVICES);
    let node = node(devices, &location(devices, serial)?)?;
    let device =
        OpenOptions::new().read(true).write(true).open(&node).map_err(|e| format!("{}: {e}", node.display()))?;
    let mut status = [0u8; GET_STATUS.2 as usize];
    let mut transfer = ControlTransfer {
        request_type: GET_STATUS.0,
        request: GET_STATUS.1,
        value: 0,
        index: 0,
        length: GET_STATUS.2,
        timeout_ms: ANSWER_MS,
        data: status.as_mut_ptr().cast(),
    };
    // SAFETY: `transfer` is the struct this ioctl takes, and `data` points at
    // `length` writable bytes that outlive the call.
    #[allow(unsafe_code, reason = "std exposes no USB control transfer; see the manifest")]
    let read = unsafe { libc::ioctl(device.as_raw_fd(), USBDEVFS_CONTROL, &raw mut transfer) };
    if read < 0 {
        return Err(format!(
            "{}: the device did not answer GET_STATUS: {}",
            node.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A sysfs tree: one directory per `(location, serial, bus, device)`; a hub has no serial.
    pub(crate) fn usb_devices(devices: &[(&str, Option<&str>, u32, u32)]) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("esp32-hil-usb-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (location, serial, bus, device) in devices {
            let dir = root.join(location);
            std::fs::create_dir_all(&dir).expect("device dir");
            std::fs::write(dir.join("busnum"), format!("{bus}\n")).expect("busnum");
            std::fs::write(dir.join("devnum"), format!("{device}\n")).expect("devnum");
            if let Some(s) = serial {
                std::fs::write(dir.join("serial"), format!("{s}\n")).expect("serial");
            }
        }
        root
    }

    const TWO_CORES3: [(&str, Option<&str>, u32, u32); 3] =
        [("3-7", None, 3, 5), ("3-7.1", Some("24:58:7C:E9:32:48"), 3, 64), ("3-7.2", Some("1C:DB:D4:BA:7D:8C"), 3, 69)];

    /// Two CoreS3 on one hub: each MAC finds its own location, and nothing else does.
    #[test]
    fn a_device_is_located_by_its_serial_among_its_neighbours() {
        let bus = usb_devices(&TWO_CORES3);
        assert_eq!(location(&bus, "24:58:7C:E9:32:48").as_deref(), Ok("3-7.1"));
        assert_eq!(location(&bus, "1C:DB:D4:BA:7D:8C").as_deref(), Ok("3-7.2"));
        assert!(location(&bus, "24:58:7C:E9:32:49").is_err(), "an absent board is not guessed at");
    }

    /// The node is named by bus and device number, three digits each, as usbfs names it.
    #[test]
    fn a_device_node_is_its_bus_and_device_number() {
        let bus = usb_devices(&TWO_CORES3);
        assert_eq!(node(&bus, "3-7.2"), Ok(PathBuf::from("/dev/bus/usb/003/069")));
        assert!(node(&bus, "3-9").is_err(), "a location nothing is plugged into has no node");
    }

    /// The request code is the kernel's, which the struct's size is part of.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_request_is_usbfs_control() {
        assert_eq!(USBDEVFS_CONTROL, 0xC018_5500);
    }
}
