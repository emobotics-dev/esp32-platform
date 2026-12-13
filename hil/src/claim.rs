// SPDX-License-Identifier: MIT OR Apache-2.0
//! A board's USB device, claimed for the run, by every container on the machine.
//!
//! Boundary: **an exclusive claim on the USB device behind a board's port, kept
//! across the device leaving and rejoining the bus.** Naming the holder is
//! [`crate::lock`]'s.
//!
//! [`crate::lock`]'s lockfile excludes only runs that see its directory, and
//! containers share no directory here: each mounts its own project and nothing
//! else of the host. They do share `/dev`, the host's devtmpfs, so the inode of
//! a board's `/dev/bus/usb/BBB/DDD` node is the same object in all of them, and
//! an `flock` on it excludes across them. Opening the node read-only claims no
//! interface and touches neither the tty nor its control lines.
//!
//! The node is per enumeration: when the chip takes its USB device down with
//! it, the device returns under a new number. Every reopen of the port goes
//! through [`crate::serial::open_when_back`], which calls [`follow`] first; a
//! run that finds the new node claimed by another stops there, loudly.

use std::{
    fs::File,
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Where the kernel lists ttys, each linking to its device.
const SYS_CLASS_TTY: &str = "/sys/class/tty";

/// The claim of this run, if it claims a board at all. Unit tests never do.
static CLAIM: Mutex<Option<Claim>> = Mutex::new(None);

#[derive(Debug)]
enum Claim {
    /// The run claims the board, whose device is not on the bus yet.
    Pending,
    /// Held while open: `flock` belongs to the open file description.
    Held { node: PathBuf, file: File },
}

/// Claim the USB device behind `port` for this run. A port that is not on the
/// bus yet is claimed when it appears, by [`follow`].
///
/// # Errors
/// If another run, in any container, holds the device.
pub fn claim(port: &str) -> Result<(), String> {
    *CLAIM.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Claim::Pending);
    follow(port)
}

/// Keep the claim on the device behind `port`: a no-op while it is the device
/// claimed, a new claim when it rejoined the bus under a new node. Outside a
/// run that claims a board, nothing.
///
/// # Errors
/// If another run took the device while it was off the bus, or it cannot be read.
pub fn follow(port: &str) -> Result<(), String> {
    let mut claim = CLAIM.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(current) = claim.as_ref() else { return Ok(()) };
    let Some(node) = usb_node(Path::new(SYS_CLASS_TTY), Path::new(port)) else {
        // Not on the bus yet, or not a USB port: nothing to claim now.
        return Ok(());
    };
    if let Claim::Held { file, .. } = current
        && same_device(file, &node)
    {
        return Ok(());
    }
    let file = File::open(&node).map_err(|e| format!("{}: {e}", node.display()))?;
    take(&file).map_err(|e| refusal(port, &node, &e))?;
    if let Some(Claim::Held { node: before, .. }) = claim.as_ref() {
        eprintln!("esp32-hil: holding {}, the device's new node (was {})", node.display(), before.display());
    }
    *claim = Some(Claim::Held { node, file });
    Ok(())
}

/// The node this run holds, for the run's own report.
#[must_use]
pub fn held() -> Option<PathBuf> {
    match &*CLAIM.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
        Some(Claim::Held { node, .. }) => Some(node.clone()),
        _ => None,
    }
}

fn take(file: &File) -> io::Result<()> {
    // SAFETY: the descriptor is borrowed from `file`, alive across the call;
    // `flock` takes no pointer.
    #[allow(unsafe_code, reason = "std exposes no advisory file lock; see the manifest")]
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn refusal(port: &str, node: &Path, e: &io::Error) -> String {
    if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
        return format!("cannot claim {} for {port}: {e}", node.display());
    }
    format!(
        "the USB device behind {port} ({}) is claimed by another run, in this container or \
         another one on this machine.\nNOT reclaiming it. The claim ends when that run exits, \
         however it exits.",
        node.display()
    )
}

/// Whether `node` is still the device `file` holds: the device number changes
/// with each enumeration.
fn same_device(file: &File, node: &Path) -> bool {
    match (file.metadata(), std::fs::metadata(node)) {
        (Ok(held), Ok(now)) => held.rdev() == now.rdev(),
        _ => false,
    }
}

/// The usbfs node of the USB device `port` belongs to, from sysfs under
/// `class_tty`; `None` when the port is absent or not on USB.
fn usb_node(class_tty: &Path, port: &Path) -> Option<PathBuf> {
    let tty = std::fs::canonicalize(port).ok()?;
    let device = std::fs::canonicalize(class_tty.join(tty.file_name()?).join("device")).ok()?;
    let usb = device.ancestors().find(|d| d.join("busnum").is_file() && d.join("devnum").is_file())?;
    let number = |name: &str| std::fs::read_to_string(usb.join(name)).ok()?.trim().parse::<u32>().ok();
    Some(PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", number("busnum")?, number("devnum")?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory of this test's own.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("esp32-hil-claim-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    /// A port whose tty sits under an interface of a USB device at bus 3, device 20,
    /// as `cdc_acm` lists it.
    #[test]
    fn a_ports_node_is_its_usb_devices_bus_and_number() {
        let root = scratch("node");
        let usb = root.join("devices/usb3/3-7/3-7.1");
        let interface = usb.join("3-7.1:1.0");
        std::fs::create_dir_all(&interface).expect("interface");
        std::fs::write(usb.join("busnum"), "3\n").expect("busnum");
        std::fs::write(usb.join("devnum"), "20\n").expect("devnum");
        let class = root.join("class/tty/ttyACM0");
        std::fs::create_dir_all(&class).expect("class");
        std::os::unix::fs::symlink(&interface, class.join("device")).expect("device link");
        let dev = root.join("dev");
        std::fs::create_dir_all(&dev).expect("dev");
        std::fs::write(dev.join("ttyACM0"), "").expect("tty");
        std::os::unix::fs::symlink(dev.join("ttyACM0"), dev.join("by-id-board")).expect("by-id");

        let node = usb_node(&root.join("class/tty"), &dev.join("by-id-board"));
        assert_eq!(node, Some(PathBuf::from("/dev/bus/usb/003/020")));
    }

    /// A tty with no USB device above it, such as a pseudo-terminal, has no node to claim.
    #[test]
    fn a_port_off_usb_has_no_node() {
        let root = scratch("off-usb");
        let class = root.join("class/tty/pts0");
        std::fs::create_dir_all(root.join("platform/serial0")).expect("device");
        std::fs::create_dir_all(&class).expect("class");
        std::os::unix::fs::symlink(root.join("platform/serial0"), class.join("device")).expect("link");
        std::fs::write(root.join("pts0"), "").expect("tty");
        assert_eq!(usb_node(&root.join("class/tty"), &root.join("pts0")), None);
        assert_eq!(usb_node(&root.join("class/tty"), &root.join("absent")), None);
    }

    /// A second claim on a node held by an open description is refused, and named so.
    #[test]
    fn a_held_node_refuses_a_second_claim() {
        let node = scratch("held").join("node");
        std::fs::write(&node, "").expect("node");
        let first = File::open(&node).expect("open");
        take(&first).expect("first claim");
        let second = File::open(&node).expect("open");
        let e = take(&second).expect_err("second claim");
        assert!(refusal("/dev/serial/by-id/x", &node, &e).contains("claimed by another run"));
        drop(first);
        take(&second).expect("free once the holder closes");
    }

    /// The node a description holds is told from another by device number, so a
    /// device back under a new number is claimed afresh.
    #[test]
    #[cfg_attr(miri, ignore = "needs the kernel: Miri's fstat has no device number")]
    fn a_device_is_told_by_its_number() {
        let held = File::open("/dev/null").expect("null");
        assert!(same_device(&held, Path::new("/dev/null")));
        assert!(!same_device(&held, Path::new("/dev/zero")));
        assert!(!same_device(&held, Path::new("/dev/absent")));
    }
}
