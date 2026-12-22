// SPDX-License-Identifier: MIT
//! DRM PRIME dmabuf backing for VA-API surfaces (`vaExportSurfaceHandle`).
//!
//! Uses `virtio-gpu` GEM BOs (`DRM_IOCTL_VIRTGPU_RESOURCE_CREATE` +
//! `DRM_IOCTL_VIRTGPU_MAP` + `DRM_IOCTL_PRIME_HANDLE_TO_FD`) when a virtio-gpu
//! render node fd is available (required by Chrome / EGL / Wayland dmabuf import),
//! with an automatic `memfd_create` fallback for headless tests and non-DRM displays.

use std::ffi::c_int;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

use crate::va_abi::{
    DRM_FORMAT_ARGB8888, DRM_FORMAT_GR88, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_NV12, DRM_FORMAT_R8,
    VA_EXPORT_SURFACE_SEPARATE_LAYERS, VA_FOURCC_BGRA, VA_FOURCC_NV12,
    VA_STATUS_ERROR_ALLOCATION_FAILED, VA_STATUS_ERROR_OPERATION_FAILED, VA_STATUS_SUCCESS,
    VADRMPRIMELayer, VADRMPRIMEObject, VADRMPRIMESurfaceDescriptor, VAStatus,
};

// Linux DRM / VirtIO-GPU ioctl definitions (x86_64)
const DRM_IOCTL_BASE: u32 = b'd' as u32;
const DRM_COMMAND_BASE: u32 = 0x40;

const fn iowr(ty: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((3u32 << 30) | ((size as u32) << 16) | (ty << 8) | nr) as libc::c_ulong
}
const fn iow(ty: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((1u32 << 30) | ((size as u32) << 16) | (ty << 8) | nr) as libc::c_ulong
}

#[repr(C)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
struct DrmVirtgpuResourceCreate {
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    stride: u32,
}

#[repr(C)]
struct DrmVirtgpuMap {
    handle: u32,
    pad: u32,
    offset: u64,
}

const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = iow(DRM_IOCTL_BASE, 0x09, size_of::<DrmGemClose>());
const DRM_IOCTL_PRIME_HANDLE_TO_FD: libc::c_ulong =
    iowr(DRM_IOCTL_BASE, 0x2d, size_of::<DrmPrimeHandle>());
const DRM_IOCTL_VIRTGPU_MAP: libc::c_ulong = iowr(
    DRM_IOCTL_BASE,
    DRM_COMMAND_BASE + 0x01,
    size_of::<DrmVirtgpuMap>(),
);
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE: libc::c_ulong = iowr(
    DRM_IOCTL_BASE,
    DRM_COMMAND_BASE + 0x04,
    size_of::<DrmVirtgpuResourceCreate>(),
);

const DRM_CLOEXEC: u32 = libc::O_CLOEXEC as u32;
const DRM_RDWR: u32 = libc::O_RDWR as u32;
const PIPE_BUFFER: u32 = 0;
const VIRGL_FORMAT_R8_UNORM: u32 = 64;
const VIRGL_BIND_SAMPLER_VIEW: u32 = 1 << 3;
const VIRGL_BIND_LINEAR: u32 = 1 << 21;

/// Owned mmap'd backing buffer for a VA surface that can be exported as a DRM PRIME fd.
pub struct SurfaceBacking {
    prime_fd: OwnedFd,
    drm_fd: Option<c_int>,
    gem_handle: u32,
    ptr: *mut u8,
    size: usize,
    is_virtio_gpu: bool,
}

// SAFETY: `SurfaceBacking` is exclusively accessed while holding the driver mutex.
unsafe impl Send for SurfaceBacking {}

impl Drop for SurfaceBacking {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.size > 0 {
            unsafe {
                libc::munmap(self.ptr.cast::<libc::c_void>(), self.size);
            }
            self.ptr = ptr::null_mut();
        }
        if let Some(drm_fd) = self.drm_fd
            && self.gem_handle != 0
        {
            let close = DrmGemClose {
                handle: self.gem_handle,
                pad: 0,
            };
            unsafe {
                libc::ioctl(drm_fd, DRM_IOCTL_GEM_CLOSE, &close);
            }
            self.gem_handle = 0;
        }
    }
}

impl SurfaceBacking {
    /// Allocate a backing buffer of at least `size` bytes.
    /// Tries a `virtio-gpu` GEM BO on `drm_fd` first, then falls back to `memfd_create`.
    pub fn allocate(drm_fd: Option<c_int>, size: usize) -> io::Result<Self> {
        let aligned_size = (size.max(4096) + 4095) & !4095;
        if let Some(fd) = drm_fd
            && fd >= 0
            && let Ok(bo) = Self::allocate_virtio_gpu(fd, aligned_size)
        {
            return Ok(bo);
        }
        Self::allocate_memfd(aligned_size)
    }

    fn allocate_virtio_gpu(drm_fd: c_int, size: usize) -> io::Result<Self> {
        let size_u32 = u32::try_from(size)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "BO size overflow"))?;
        let mut create = DrmVirtgpuResourceCreate {
            target: PIPE_BUFFER,
            format: VIRGL_FORMAT_R8_UNORM,
            bind: VIRGL_BIND_SAMPLER_VIEW | VIRGL_BIND_LINEAR,
            width: size_u32,
            height: 1,
            depth: 1,
            array_size: 1,
            last_level: 0,
            nr_samples: 0,
            flags: 0,
            bo_handle: 0,
            res_handle: 0,
            size: size_u32,
            stride: size_u32,
        };
        if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &mut create) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let bo_handle = create.bo_handle;

        let cleanup_gem = |h: u32| {
            let close = DrmGemClose { handle: h, pad: 0 };
            unsafe {
                libc::ioctl(drm_fd, DRM_IOCTL_GEM_CLOSE, &close);
            }
        };

        let mut map = DrmVirtgpuMap {
            handle: bo_handle,
            pad: 0,
            offset: 0,
        };
        if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_VIRTGPU_MAP, &mut map) } < 0 {
            let err = io::Error::last_os_error();
            cleanup_gem(bo_handle);
            return Err(err);
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                drm_fd,
                map.offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            cleanup_gem(bo_handle);
            return Err(err);
        }

        let mut prime = DrmPrimeHandle {
            handle: bo_handle,
            flags: DRM_CLOEXEC | DRM_RDWR,
            fd: -1,
        };
        if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut prime) } < 0
            || prime.fd < 0
        {
            let err = io::Error::last_os_error();
            unsafe { libc::munmap(ptr, size) };
            cleanup_gem(bo_handle);
            return Err(err);
        }

        Ok(Self {
            prime_fd: unsafe { OwnedFd::from_raw_fd(prime.fd) },
            drm_fd: Some(drm_fd),
            gem_handle: bo_handle,
            ptr: ptr.cast::<u8>(),
            size,
            is_virtio_gpu: true,
        })
    }

    fn allocate_memfd(size: usize) -> io::Result<Self> {
        let fd = unsafe {
            libc::syscall(
                libc::SYS_memfd_create,
                c"rsl-vaapi-surface".as_ptr(),
                libc::MFD_CLOEXEC,
            ) as c_int
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                owned.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            prime_fd: owned,
            drm_fd: None,
            gem_handle: 0,
            ptr: ptr.cast::<u8>(),
            size,
            is_virtio_gpu: false,
        })
    }

    #[must_use]
    pub fn is_virtio_gpu(&self) -> bool {
        self.is_virtio_gpu
    }

    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }

    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.size) }
    }

    /// Populate a `VADRMPRIMESurfaceDescriptor` with a freshly `dup`'d file descriptor.
    #[allow(clippy::too_many_arguments)]
    pub fn export_drm_prime_2(
        &self,
        fourcc: u32,
        width: u32,
        height: u32,
        stride: u32,
        uv_offset: u32,
        uv_stride: u32,
        flags: u32,
        desc: &mut VADRMPRIMESurfaceDescriptor,
    ) -> VAStatus {
        let dup_fd = unsafe { libc::fcntl(self.prime_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        }
        let Ok(obj_size) = u32::try_from(self.size) else {
            unsafe { libc::close(dup_fd) };
            return VA_STATUS_ERROR_OPERATION_FAILED;
        };

        *desc = VADRMPRIMESurfaceDescriptor::default();
        desc.fourcc = fourcc;
        desc.width = width;
        desc.height = height;
        desc.num_objects = 1;
        desc.objects[0] = VADRMPRIMEObject {
            fd: dup_fd,
            size: obj_size,
            drm_format_modifier: DRM_FORMAT_MOD_LINEAR,
        };

        let separate = (flags & VA_EXPORT_SURFACE_SEPARATE_LAYERS) != 0;
        if fourcc == VA_FOURCC_NV12 {
            if separate {
                desc.num_layers = 2;
                desc.layers[0] = VADRMPRIMELayer {
                    drm_format: DRM_FORMAT_R8,
                    num_planes: 1,
                    object_index: [0, 0, 0, 0],
                    offset: [0, 0, 0, 0],
                    pitch: [stride, 0, 0, 0],
                };
                desc.layers[1] = VADRMPRIMELayer {
                    drm_format: DRM_FORMAT_GR88,
                    num_planes: 1,
                    object_index: [0, 0, 0, 0],
                    offset: [uv_offset, 0, 0, 0],
                    pitch: [uv_stride, 0, 0, 0],
                };
            } else {
                desc.num_layers = 1;
                desc.layers[0] = VADRMPRIMELayer {
                    drm_format: DRM_FORMAT_NV12,
                    num_planes: 2,
                    object_index: [0, 0, 0, 0],
                    offset: [0, uv_offset, 0, 0],
                    pitch: [stride, uv_stride, 0, 0],
                };
            }
        } else if fourcc == VA_FOURCC_BGRA {
            desc.num_layers = 1;
            desc.layers[0] = VADRMPRIMELayer {
                drm_format: DRM_FORMAT_ARGB8888,
                num_planes: 1,
                object_index: [0, 0, 0, 0],
                offset: [0, 0, 0, 0],
                pitch: [stride, 0, 0, 0],
            };
        } else {
            unsafe { libc::close(dup_fd) };
            return VA_STATUS_ERROR_OPERATION_FAILED;
        }
        VA_STATUS_SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::va_abi::VA_EXPORT_SURFACE_COMPOSED_LAYERS;

    #[test]
    fn test_memfd_fallback_and_drm_prime_2_export() {
        let mut backing = SurfaceBacking::allocate(None, 128 * 96).expect("allocate memfd");
        assert!(!backing.is_virtio_gpu());
        backing.as_mut_slice()[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0x40]);

        let mut desc = VADRMPRIMESurfaceDescriptor::default();
        let st = backing.export_drm_prime_2(
            VA_FOURCC_NV12,
            128,
            64,
            128,
            128 * 64,
            128,
            VA_EXPORT_SURFACE_SEPARATE_LAYERS,
            &mut desc,
        );
        assert_eq!(st, VA_STATUS_SUCCESS);
        assert_eq!(desc.num_objects, 1);
        assert_eq!(desc.num_layers, 2);
        assert_eq!(desc.layers[0].drm_format, DRM_FORMAT_R8);
        assert_eq!(desc.layers[1].drm_format, DRM_FORMAT_GR88);
        assert_eq!(desc.layers[1].offset[0], 128 * 64);
        assert!(desc.objects[0].fd >= 0);
        unsafe { libc::close(desc.objects[0].fd) };

        let mut desc2 = VADRMPRIMESurfaceDescriptor::default();
        let st2 = backing.export_drm_prime_2(
            VA_FOURCC_NV12,
            128,
            64,
            128,
            128 * 64,
            128,
            VA_EXPORT_SURFACE_COMPOSED_LAYERS,
            &mut desc2,
        );
        assert_eq!(st2, VA_STATUS_SUCCESS);
        assert_eq!(desc2.num_layers, 1);
        assert_eq!(desc2.layers[0].drm_format, DRM_FORMAT_NV12);
        assert_eq!(desc2.layers[0].num_planes, 2);
        unsafe { libc::close(desc2.objects[0].fd) };
    }
}
