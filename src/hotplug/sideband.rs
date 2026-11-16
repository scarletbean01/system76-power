// Copyright 2018-2021 System76 <info@system76.com>
//
// SPDX-License-Identifier: GPL-3.0-only

use libc::{
    c_int, c_void, close, mmap, open, MAP_FAILED, MAP_SHARED, O_RDWR, PROT_READ, PROT_WRITE,
};

use std::{ffi::CString, io, ptr};

pub const PCR_BASE_ADDRESS: usize = 0xFD00_0000;

// P2SB private registers.
const P2SB_PORTID_SHIFT: u32 = 16;

// GPIO sideband registers.
const REG_PCH_GPIO_PADBAR: u32 = 0xc;

#[derive(Debug, thiserror::Error)]
pub enum SidebandError {
    #[error("failed to open /dev/mem: {}", _0)]
    DevMemOpen(io::Error),
    #[error("failed to map sideband memory: {}", _0)]
    MapFailed(io::Error),
}

pub struct Sideband {
    pub addr: u64,
}

impl Sideband {
    pub unsafe fn new(sbreg_phys: usize) -> Result<Self, SidebandError> {
        let mem_str = CString::new("/dev/mem").unwrap();
        let memfd: c_int = open(mem_str.as_ptr(), O_RDWR);
        if memfd == -1 {
            return Err(SidebandError::DevMemOpen(io::Error::last_os_error()));
        }

        let sbreg_virt = mmap(
            sbreg_phys as *mut c_void,
            1 << 24,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            memfd,
            sbreg_phys as i64,
        );

        close(memfd);

        if sbreg_virt == MAP_FAILED {
            return Err(SidebandError::MapFailed(io::Error::last_os_error()));
        }

        Ok(Self { addr: sbreg_virt as u64 })
    }
}

/// Size of the mapped sideband register space.
const SBREG_SIZE: u64 = 1 << 24;

impl Sideband {
    /// The address of the 32-bit register `reg` of `port`, if it is aligned
    /// and lies entirely inside the mapping.
    fn register(&self, port: u8, reg: u32) -> Option<*mut u32> {
        let offset = (u64::from(port) << P2SB_PORTID_SHIFT).checked_add(u64::from(reg))?;
        let end = offset.checked_add(std::mem::size_of::<u32>() as u64)?;

        (offset % 4 == 0 && end <= SBREG_SIZE).then(|| (self.addr + offset) as *mut u32)
    }

    /// The offsets of the two configuration words of `pad`, from the pad
    /// base address the hardware reports. `None` if they do not fit.
    unsafe fn pad_registers(&self, port: u8, pad: u8) -> Option<(u32, u32)> {
        let padbar: u32 = unsafe { self.read(port, REG_PCH_GPIO_PADBAR) };
        let dw0 = padbar.checked_add(u32::from(pad) * 8)?;
        let dw1 = dw0.checked_add(4)?;
        Some((dw0, dw1))
    }

    #[must_use]
    pub unsafe fn read(&self, port: u8, reg: u32) -> u32 {
        match self.register(port, reg) {
            // SAFETY: `register` only returns aligned addresses inside the mapping.
            Some(addr) => unsafe { ptr::read_volatile(addr) },
            None => 0,
        }
    }

    pub unsafe fn write(&self, port: u8, reg: u32, value: u32) {
        if let Some(addr) = self.register(port, reg) {
            // SAFETY: `register` only returns aligned addresses inside the mapping.
            unsafe { ptr::write_volatile(addr, value) };
        }
    }

    #[must_use]
    pub unsafe fn gpio(&self, port: u8, pad: u8) -> u64 {
        let Some((dw0, dw1)) = (unsafe { self.pad_registers(port, pad) }) else { return 0 };

        let dw1: u32 = unsafe { self.read(port, dw1) };
        let dw0: u32 = unsafe { self.read(port, dw0) };

        u64::from(dw0) | (u64::from(dw1) << 32)
    }

    pub unsafe fn set_gpio(&self, port: u8, pad: u8, value: u64) {
        let Some((dw0, dw1)) = (unsafe { self.pad_registers(port, pad) }) else { return };

        unsafe {
            self.write(port, dw1, (value >> 32) as u32);
            self.write(port, dw0, value as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_rejects_unaligned_and_out_of_range_offsets() {
        let sideband = Sideband { addr: 0x1000_0000 };

        assert_eq!(sideband.register(0, 0), Some(0x1000_0000 as *mut u32));
        assert_eq!(sideband.register(0x6a, 0x0c), Some(0x106a_000c as *mut u32));
        // Unaligned.
        assert_eq!(sideband.register(0x6a, 0x0d), None);
        // The last word of the mapping fits; anything crossing its end does not.
        assert!(sideband.register(0xff, 0xfffc).is_some());
        assert_eq!(sideband.register(0xff, 0x1_0000), None);
        assert_eq!(sideband.register(0xff, u32::MAX - 3), None);
    }
}
