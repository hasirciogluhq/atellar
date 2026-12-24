//! The eBPF programs of the Atellar data plane.
//!
//! They read packet and socket data only, so one object runs on every kernel
//! from 5.10 on, without kernel BTF.
#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

mod backbone;
mod container;
mod flow;
mod maps;
mod packet;
mod sock;

#[unsafe(no_mangle)]
#[unsafe(link_section = "license")]
static LICENSE: [u8; 13] = *b"Dual BSD/GPL\0";

/// Never linked: the programs contain no code that can panic.
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
