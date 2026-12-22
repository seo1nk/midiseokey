//! RAII CPU denormal (subnormal) flush-to-zero guard (`ScopedDenormalGuard`).
//!
//! Per `docs/architecture.md` §4.3:
//! - On `aarch64` (Apple Silicon), sets `FPCR.FZ` (bit 24) to flush subnormal floating-point
//!   values to zero in hardware and restores the previous `FPCR` value on drop.
//! - On `x86_64`, sets `MXCSR` `FTZ` (bit 15) and `DAZ` (bit 6) and restores previous `MXCSR`
//!   on drop.
//!
//! Eliminates severe CPU spikes during piano string decay tails and reverb reverberation tails.

// Rationale: Reading/writing CPU floating-point control registers (`FPCR` on aarch64,
// `MXCSR` on x86_64) requires architecture-specific inline assembly / intrinsics.
#![allow(unsafe_code)]

/// RAII guard enabling hardware flush-to-zero (`FTZ/DAZ` on x86_64, `FPCR.FZ` on aarch64)
/// for the lifetime of an audio callback invocation.
#[derive(Debug)]
pub struct ScopedDenormalGuard {
    #[cfg(target_arch = "aarch64")]
    prev_fpcr: u64,
    #[cfg(target_arch = "x86_64")]
    prev_mxcsr: u32,
}

impl Default for ScopedDenormalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopedDenormalGuard {
    /// Enables hardware denormal flush-to-zero and returns an RAII guard restoring prior flags on drop.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            const FPCR_FZ_BIT: u64 = 1 << 24;
            let prev_fpcr: u64;
            // SAFETY: Reading and setting bit 24 (`FZ`, Flush-to-Zero) of the thread-local
            // `FPCR` control register is architectural on AArch64 and restored in `Drop`.
            unsafe {
                core::arch::asm!(
                    "mrs {prev}, fpcr",
                    prev = out(reg) prev_fpcr,
                    options(nomem, nostack, preserves_flags),
                );
                let next_fpcr = prev_fpcr | FPCR_FZ_BIT;
                if next_fpcr != prev_fpcr {
                    core::arch::asm!(
                        "msr fpcr, {next}",
                        next = in(reg) next_fpcr,
                        options(nomem, nostack, preserves_flags),
                    );
                }
            }
            Self { prev_fpcr }
        }

        #[cfg(target_arch = "x86_64")]
        {
            // Bit 15: FTZ (Flush-To-Zero), Bit 6: DAZ (Denormals-Are-Zero)
            const MXCSR_FTZ_DAZ: u32 = (1 << 15) | (1 << 6);
            let prev_mxcsr = mxcsr();
            let next = prev_mxcsr | MXCSR_FTZ_DAZ;
            if next != prev_mxcsr {
                set_mxcsr(next);
            }
            Self { prev_mxcsr }
        }

        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            Self {}
        }
    }

    /// Returns `true` if flush-to-zero is currently active in the CPU's FP control register.
    #[inline]
    #[must_use]
    pub fn is_flush_to_zero_enabled() -> bool {
        #[cfg(target_arch = "aarch64")]
        {
            const FPCR_FZ_BIT: u64 = 1 << 24;
            let fpcr: u64;
            // SAFETY: Reading thread-local `FPCR` has no side effects.
            unsafe {
                core::arch::asm!(
                    "mrs {val}, fpcr",
                    val = out(reg) fpcr,
                    options(nomem, nostack, preserves_flags),
                );
            }
            (fpcr & FPCR_FZ_BIT) != 0
        }

        #[cfg(target_arch = "x86_64")]
        {
            const MXCSR_FTZ_DAZ: u32 = (1 << 15) | (1 << 6);
            (mxcsr() & MXCSR_FTZ_DAZ) == MXCSR_FTZ_DAZ
        }

        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            false
        }
    }
}

/// The calling thread's floating-point settings.
#[cfg(target_arch = "x86_64")]
#[inline]
fn mxcsr() -> u32 {
    let mut value = 0_u32;
    // SAFETY: SSE is always available on x86_64. This only writes to `value`.
    unsafe {
        core::arch::asm!(
            "stmxcsr [{at}]",
            at = in(reg) &raw mut value,
            options(nostack, preserves_flags),
        );
    }
    value
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn set_mxcsr(value: u32) {
    // SAFETY: Affects the calling thread only. Callers pass a value read from
    // the register, with nothing but the two flush bits added.
    unsafe {
        core::arch::asm!(
            "ldmxcsr [{at}]",
            at = in(reg) &raw const value,
            options(nostack, preserves_flags),
        );
    }
}

impl Drop for ScopedDenormalGuard {
    #[inline]
    fn drop(&mut self) {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: Restores the exact `FPCR` value saved when this guard was created.
            unsafe {
                core::arch::asm!(
                    "msr fpcr, {prev}",
                    prev = in(reg) self.prev_fpcr,
                    options(nomem, nostack, preserves_flags),
                );
            }
        }

        #[cfg(target_arch = "x86_64")]
        {
            set_mxcsr(self.prev_mxcsr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::hint::black_box;

    #[test]
    fn denormal_guard_flushes_subnormals_and_restores_register_on_drop() {
        let before = ScopedDenormalGuard::is_flush_to_zero_enabled();
        {
            let _guard = ScopedDenormalGuard::new();
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            {
                assert!(ScopedDenormalGuard::is_flush_to_zero_enabled());
                let min_normal = black_box(f32::MIN_POSITIVE);
                let subnormal = black_box(min_normal) * black_box(0.5_f32);
                assert_eq!(subnormal, 0.0_f32, "subnormal must flush to exact zero");
            }
        }
        assert_eq!(ScopedDenormalGuard::is_flush_to_zero_enabled(), before);
    }
}
