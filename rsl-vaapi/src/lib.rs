// SPDX-License-Identifier: MIT
//! RSL VA-API driver (`rsl_drv_video.so`) bridging Linux apps (Chrome, Firefox,
//! mpv, FFmpeg, GStreamer) to RenkuOS `renku-venus` hardware video decode/encode
//! over `AF_VSOCK:20005`.

pub mod bitstream;
pub mod driver;
pub mod drm_prime;
pub mod transport;
pub mod va_abi;

use crate::va_abi::{VADriverContextP, VAStatus};

macro_rules! export_va_driver_init {
    ($($name:ident),* $(,)?) => {
        $(
            /// VA-API driver initialization entrypoint discovered by `libva.so.2`.
            ///
            /// # Safety
            /// `ctx` must be a valid `VADriverContextP` allocated by `libva`.
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(ctx: VADriverContextP) -> VAStatus {
                unsafe { driver::va_driver_init(ctx) }
            }
        )*
    };
}

// Export entrypoints across libva 2.x minor versions (Ubuntu 20.04..26.04, Debian 11..13, Fedora).
export_va_driver_init!(
    __vaDriverInit_1_0,
    __vaDriverInit_1_8,
    __vaDriverInit_1_10,
    __vaDriverInit_1_12,
    __vaDriverInit_1_14,
    __vaDriverInit_1_15,
    __vaDriverInit_1_16,
    __vaDriverInit_1_17,
    __vaDriverInit_1_18,
    __vaDriverInit_1_19,
    __vaDriverInit_1_20,
    __vaDriverInit_1_21,
    __vaDriverInit_1_22,
    __vaDriverInit_1_23,
    __vaDriverInit_1_24,
    __vaDriverInit_1_25,
);
