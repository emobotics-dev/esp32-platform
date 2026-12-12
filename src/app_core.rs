// SPDX-License-Identifier: MIT OR Apache-2.0
//! Work on the second core: an esp-rtos `InterruptExecutor` started there.

extern crate alloc;

use embassy_executor::SendSpawner;
use esp_hal::{
    interrupt::{Priority, software::Instance as SoftwareInterruptInstance},
    peripherals::CPU_CTRL,
    system::{AppCoreGuard, Cpu, CpuControl, Stack},
};
use esp_rtos::embassy::InterruptExecutor;

use crate::stack::StackPaint;

/// The second core's stack, painted by that core as it starts.
static STACK: StackPaint = StackPaint::new();

/// The second core's stack as `(used, size)` in bytes, once [`run_app_core`] started it.
#[must_use]
pub fn stack_used() -> Option<(usize, usize)> {
    Some((STACK.used()?, STACK.size()?))
}

/// Start the second core on an executor at `prio`. `init` runs there, with the
/// executor's spawner, to spawn that core's tasks. Call from the first core.
///
/// The core is parked first: probe-rs's JTAG reset does not always return its
/// control registers to power-on state, and `start_app_core` would then find it
/// running. `sw_int` is a software interrupt esp-hal leaves to applications
/// (`FROM_CPU_INTR2` or `3`). Dropping the guard stops the core.
///
/// # Panics
/// If the core cannot be started.
pub fn run_app_core<const N: usize, const SWI: u8, F>(
    cpu_ctrl: CPU_CTRL<'static>,
    sw_int: impl SoftwareInterruptInstance<SWI> + 'static,
    stack: &'static mut Stack<N>,
    prio: Priority,
    init: F,
) -> AppCoreGuard<'static>
where
    F: FnOnce(SendSpawner) + Send + 'static,
{
    let mut cpu = CpuControl::new(cpu_ctrl);
    // SAFETY: this runs on the first core, never the one being parked.
    unsafe { cpu.park_core(Cpu::AppCpu) };
    // Leaked, not a static: a static's type cannot name the generic `SWI`.
    // An address, not the pointer: the entry closure must be `Send`.
    let bottom = stack.mem.as_mut_ptr().cast::<u32>().expose_provenance();
    let exec: &'static mut InterruptExecutor<SWI> =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(InterruptExecutor::new(sw_int)));
    #[expect(clippy::expect_used, reason = "a second core that will not start is a broken chip")]
    cpu.start_app_core(stack, move || {
        // SAFETY: the stack this core runs on, a static lent to it alone; first, so
        // nothing lives below this frame yet.
        unsafe { STACK.paint_own(core::ptr::with_exposed_provenance_mut(bottom), N) };
        init(exec.start(prio));
        loop {
            wait_for_interrupt();
        }
    })
    .expect("start_app_core")
}

/// Sleep until an interrupt: the executor wakes on its own.
fn wait_for_interrupt() {
    // SAFETY: the wait instruction, which touches no memory.
    #[cfg(target_arch = "xtensa")]
    unsafe {
        core::arch::asm!("waiti 0");
    }
    #[cfg(target_arch = "riscv32")]
    unsafe {
        core::arch::asm!("wfi");
    }
}
