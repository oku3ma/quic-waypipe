use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs::{self, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use crate::patterns::Rect;

pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241; // 'AR24'
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

pub const GBM_BO_USE_RENDERING: u32 = 1 << 2;
pub const GBM_BO_USE_LINEAR: u32 = 1 << 4;
pub const GBM_BO_TRANSFER_WRITE: u32 = 1 << 1;

#[repr(C)]
struct GbmDeviceRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct GbmBoRaw {
    _private: [u8; 0],
}

type FnGbmCreateDevice = unsafe extern "C" fn(c_int) -> *mut GbmDeviceRaw;
type FnGbmDeviceDestroy = unsafe extern "C" fn(*mut GbmDeviceRaw);
type FnGbmDeviceGetBackendName = unsafe extern "C" fn(*mut GbmDeviceRaw) -> *const c_char;
type FnGbmBoCreate =
    unsafe extern "C" fn(*mut GbmDeviceRaw, u32, u32, u32, u32) -> *mut GbmBoRaw;
type FnGbmBoCreateWithModifiers =
    unsafe extern "C" fn(*mut GbmDeviceRaw, u32, u32, u32, *const u64, u32) -> *mut GbmBoRaw;
type FnGbmBoCreateWithModifiers2 =
    unsafe extern "C" fn(*mut GbmDeviceRaw, u32, u32, u32, *const u64, u32, u32) -> *mut GbmBoRaw;
type FnGbmBoDestroy = unsafe extern "C" fn(*mut GbmBoRaw);
type FnGbmBoMap = unsafe extern "C" fn(
    *mut GbmBoRaw,
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut u32,
    *mut *mut c_void,
) -> *mut c_void;
type FnGbmBoUnmap = unsafe extern "C" fn(*mut GbmBoRaw, *mut c_void);
type FnGbmBoGetStride = unsafe extern "C" fn(*mut GbmBoRaw) -> u32;
type FnGbmBoGetStrideForPlane = unsafe extern "C" fn(*mut GbmBoRaw, c_int) -> u32;
type FnGbmBoGetOffset = unsafe extern "C" fn(*mut GbmBoRaw, c_int) -> u32;
type FnGbmBoGetPlaneCount = unsafe extern "C" fn(*mut GbmBoRaw) -> c_int;
type FnGbmBoGetFd = unsafe extern "C" fn(*mut GbmBoRaw) -> c_int;
type FnGbmBoGetFdForPlane = unsafe extern "C" fn(*mut GbmBoRaw, c_int) -> c_int;
type FnGbmBoGetModifier = unsafe extern "C" fn(*mut GbmBoRaw) -> u64;

/// Exported plane metadata for `zwp_linux_buffer_params_v1::add`.
#[derive(Debug)]
pub struct DmabufPlane {
    pub fd: OwnedFd,
    pub plane_idx: u32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

/// Dynamically loaded `libgbm.so.1` symbol table.
pub struct GbmLib {
    handle: *mut c_void,
    create_device: FnGbmCreateDevice,
    device_destroy: FnGbmDeviceDestroy,
    device_get_backend_name: Option<FnGbmDeviceGetBackendName>,
    bo_create: FnGbmBoCreate,
    bo_create_with_modifiers: Option<FnGbmBoCreateWithModifiers>,
    bo_create_with_modifiers2: Option<FnGbmBoCreateWithModifiers2>,
    bo_destroy: FnGbmBoDestroy,
    bo_map: FnGbmBoMap,
    bo_unmap: FnGbmBoUnmap,
    bo_get_stride: FnGbmBoGetStride,
    bo_get_stride_for_plane: Option<FnGbmBoGetStrideForPlane>,
    bo_get_offset: Option<FnGbmBoGetOffset>,
    bo_get_plane_count: Option<FnGbmBoGetPlaneCount>,
    bo_get_fd: FnGbmBoGetFd,
    bo_get_fd_for_plane: Option<FnGbmBoGetFdForPlane>,
    bo_get_modifier: Option<FnGbmBoGetModifier>,
}

// `GbmLib` holds immutable function pointers resolved once at load time.
unsafe impl Send for GbmLib {}
unsafe impl Sync for GbmLib {}

impl Drop for GbmLib {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                libc::dlclose(self.handle);
            }
        }
    }
}

unsafe fn load_req<T>(handle: *mut c_void, name: &CStr) -> Result<T> {
    let sym = libc::dlsym(handle, name.as_ptr());
    if sym.is_null() {
        bail!("missing required symbol `{}` in libgbm.so.1", name.to_string_lossy());
    }
    Ok(std::mem::transmute_copy(&sym))
}

unsafe fn load_opt<T>(handle: *mut c_void, name: &CStr) -> Option<T> {
    let sym = libc::dlsym(handle, name.as_ptr());
    if sym.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&sym))
    }
}

impl GbmLib {
    /// Load `libgbm.so.1` at runtime without requiring compile-time `libgbm-dev`.
    pub fn load() -> Result<Arc<Self>> {
        let handle = unsafe { libc::dlopen(c"libgbm.so.1".as_ptr(), libc::RTLD_NOW) };
        if handle.is_null() {
            let err = unsafe {
                let ptr = libc::dlerror();
                if ptr.is_null() {
                    "unknown dlopen error".to_string()
                } else {
                    CStr::from_ptr(ptr).to_string_lossy().into_owned()
                }
            };
            bail!("failed to load libgbm.so.1: {err}");
        }

        let res = unsafe {
            Ok(Self {
                handle,
                create_device: load_req(handle, c"gbm_create_device")?,
                device_destroy: load_req(handle, c"gbm_device_destroy")?,
                device_get_backend_name: load_opt(handle, c"gbm_device_get_backend_name"),
                bo_create: load_req(handle, c"gbm_bo_create")?,
                bo_create_with_modifiers: load_opt(handle, c"gbm_bo_create_with_modifiers"),
                bo_create_with_modifiers2: load_opt(handle, c"gbm_bo_create_with_modifiers2"),
                bo_destroy: load_req(handle, c"gbm_bo_destroy")?,
                bo_map: load_req(handle, c"gbm_bo_map")?,
                bo_unmap: load_req(handle, c"gbm_bo_unmap")?,
                bo_get_stride: load_req(handle, c"gbm_bo_get_stride")?,
                bo_get_stride_for_plane: load_opt(handle, c"gbm_bo_get_stride_for_plane"),
                bo_get_offset: load_opt(handle, c"gbm_bo_get_offset"),
                bo_get_plane_count: load_opt(handle, c"gbm_bo_get_plane_count"),
                bo_get_fd: load_req(handle, c"gbm_bo_get_fd")?,
                bo_get_fd_for_plane: load_opt(handle, c"gbm_bo_get_fd_for_plane"),
                bo_get_modifier: load_opt(handle, c"gbm_bo_get_modifier"),
            })
        };

        match res {
            Ok(lib) => Ok(Arc::new(lib)),
            Err(err) => {
                unsafe {
                    libc::dlclose(handle);
                }
                Err(err)
            }
        }
    }
}

/// Resolve the DRM render node path (`/dev/dri/renderD*`) matching Wayland dmabuf feedback if available.
pub fn resolve_render_node(explicit: Option<&Path>, main_device: Option<u64>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }

    if let Some(dev_id) = main_device {
        let dev = dev_id as libc::dev_t;
        let major = libc::major(dev);
        let minor = libc::minor(dev);
        let target_sys = PathBuf::from(format!("/sys/dev/char/{major}:{minor}/device"));
        if let Ok(target_canon) = fs::canonicalize(&target_sys) {
            for candidate in list_render_nodes_sorted() {
                if let Some(name) = candidate.file_name().and_then(|n| n.to_str()) {
                    let sys_dev = PathBuf::from(format!("/sys/class/drm/{name}/device"));
                    if let Ok(cand_canon) = fs::canonicalize(&sys_dev) {
                        if cand_canon == target_canon && can_open_rw(&candidate) {
                            return Ok(candidate);
                        }
                    }
                }
            }
        }
    }

    for candidate in list_render_nodes_sorted() {
        if can_open_rw(&candidate) {
            return Ok(candidate);
        }
    }

    bail!("no accessible /dev/dri/renderD* node found")
}

fn list_render_nodes_sorted() -> Vec<PathBuf> {
    let mut nodes: Vec<PathBuf> = fs::read_dir("/dev/dri")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let s = name.to_str()?;
            if s.starts_with("renderD") {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect();
    nodes.sort();
    nodes
}

fn can_open_rw(path: &Path) -> bool {
    OpenOptions::new().read(true).write(true).open(path).is_ok()
}

/// Owned `gbm_device` paired with the underlying DRM render-node file descriptor.
pub struct GbmDevice {
    lib: Arc<GbmLib>,
    _drm_fd: OwnedFd,
    raw: *mut GbmDeviceRaw,
    node_path: PathBuf,
    backend_name: String,
}

impl Drop for GbmDevice {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                (self.lib.device_destroy)(self.raw);
            }
        }
    }
}

impl GbmDevice {
    /// Open `node_path` and create a `gbm_device`.
    pub fn open(lib: Arc<GbmLib>, node_path: PathBuf) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&node_path)
            .with_context(|| format!("failed to open DRM render node {}", node_path.display()))?;
        let drm_fd: OwnedFd = file.into();
        let raw = unsafe { (lib.create_device)(drm_fd.as_raw_fd()) };
        if raw.is_null() {
            bail!(
                "gbm_create_device failed for {}",
                node_path.display()
            );
        }
        let backend_name = unsafe {
            match lib.device_get_backend_name {
                Some(f) => {
                    let p = f(raw);
                    if p.is_null() {
                        "unknown".to_string()
                    } else {
                        CStr::from_ptr(p).to_string_lossy().into_owned()
                    }
                }
                None => "unknown".to_string(),
            }
        };

        Ok(Self {
            lib,
            _drm_fd: drm_fd,
            raw,
            node_path,
            backend_name,
        })
    }

    pub fn node_path(&self) -> &Path {
        &self.node_path
    }

    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    /// Allocate a GBM buffer object compatible with CPU `gbm_bo_map` upload and compositor DMABUF import.
    pub fn create_bo(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        allowed_modifiers: &[u64],
    ) -> Result<GbmBo> {
        let linear_allowed = allowed_modifiers.is_empty()
            || allowed_modifiers.contains(&DRM_FORMAT_MOD_LINEAR);
        let implicit_allowed = allowed_modifiers.is_empty()
            || allowed_modifiers.contains(&DRM_FORMAT_MOD_INVALID);

        let mut raw: *mut GbmBoRaw = ptr::null_mut();

        // 1. Prefer explicit LINEAR modifier without GBM_BO_USE_LINEAR (Mesa rejects combining them).
        if linear_allowed {
            let linear = [DRM_FORMAT_MOD_LINEAR];
            if let Some(create_mod2) = self.lib.bo_create_with_modifiers2 {
                raw = unsafe {
                    create_mod2(
                        self.raw,
                        width,
                        height,
                        fourcc,
                        linear.as_ptr(),
                        1,
                        GBM_BO_USE_RENDERING,
                    )
                };
                if raw.is_null() {
                    raw = unsafe {
                        create_mod2(self.raw, width, height, fourcc, linear.as_ptr(), 1, 0)
                    };
                }
            }
            if raw.is_null() {
                if let Some(create_mod) = self.lib.bo_create_with_modifiers {
                    raw = unsafe {
                        create_mod(self.raw, width, height, fourcc, linear.as_ptr(), 1)
                    };
                }
            }
        }

        // 2. Fallback to any explicit advertised modifiers (gbm_bo_map handles staging if tiled).
        if raw.is_null() {
            let explicit_mods: Vec<u64> = allowed_modifiers
                .iter()
                .copied()
                .filter(|&m| m != DRM_FORMAT_MOD_INVALID)
                .collect();
            if !explicit_mods.is_empty() {
                if let Some(create_mod2) = self.lib.bo_create_with_modifiers2 {
                    raw = unsafe {
                        create_mod2(
                            self.raw,
                            width,
                            height,
                            fourcc,
                            explicit_mods.as_ptr(),
                            explicit_mods.len() as u32,
                            GBM_BO_USE_RENDERING,
                        )
                    };
                    if raw.is_null() {
                        raw = unsafe {
                            create_mod2(
                                self.raw,
                                width,
                                height,
                                fourcc,
                                explicit_mods.as_ptr(),
                                explicit_mods.len() as u32,
                                0,
                            )
                        };
                    }
                }
                if raw.is_null() {
                    if let Some(create_mod) = self.lib.bo_create_with_modifiers {
                        raw = unsafe {
                            create_mod(
                                self.raw,
                                width,
                                height,
                                fourcc,
                                explicit_mods.as_ptr(),
                                explicit_mods.len() as u32,
                            )
                        };
                    }
                }
            }
        }

        // 3. Fallback to legacy gbm_bo_create only when implicit modifier is allowed.
        if raw.is_null() && implicit_allowed {
            raw = unsafe {
                (self.lib.bo_create)(
                    self.raw,
                    width,
                    height,
                    fourcc,
                    GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
                )
            };
            if raw.is_null() {
                raw = unsafe {
                    (self.lib.bo_create)(self.raw, width, height, fourcc, GBM_BO_USE_LINEAR)
                };
            }
            if raw.is_null() {
                raw = unsafe {
                    (self.lib.bo_create)(self.raw, width, height, fourcc, GBM_BO_USE_RENDERING)
                };
            }
        }

        if raw.is_null() {
            bail!(
                "gbm_bo_create failed for fourcc=0x{fourcc:08x} ({width}x{height}) on {}",
                self.node_path.display()
            );
        }

        let modifier = unsafe {
            match self.lib.bo_get_modifier {
                Some(f) => f(raw),
                None => DRM_FORMAT_MOD_INVALID,
            }
        };

        if !allowed_modifiers.is_empty() && !allowed_modifiers.contains(&modifier) {
            unsafe {
                (self.lib.bo_destroy)(raw);
            }
            bail!(
                "allocated GBM BO modifier 0x{modifier:x} is not in compositor allowed list for fourcc=0x{fourcc:08x}"
            );
        }

        Ok(GbmBo {
            lib: Arc::clone(&self.lib),
            raw,
            width,
            height,
            modifier,
        })
    }
}

/// Owned `gbm_bo` allocation.
pub struct GbmBo {
    lib: Arc<GbmLib>,
    raw: *mut GbmBoRaw,
    width: u32,
    height: u32,
    modifier: u64,
}

impl Drop for GbmBo {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                (self.lib.bo_destroy)(self.raw);
            }
        }
    }
}

impl GbmBo {
    pub fn modifier(&self) -> u64 {
        self.modifier
    }

    /// Export all DMA-BUF plane file descriptors and layout metadata.
    pub fn export_planes(&self) -> Result<Vec<DmabufPlane>> {
        let plane_count = unsafe {
            match self.lib.bo_get_plane_count {
                Some(f) => f(self.raw).max(1) as u32,
                None => 1,
            }
        };

        let mut planes = Vec::with_capacity(plane_count as usize);
        for idx in 0..plane_count {
            let raw_fd = unsafe {
                match self.lib.bo_get_fd_for_plane {
                    Some(f) => f(self.raw, idx as c_int),
                    None => {
                        if idx == 0 {
                            (self.lib.bo_get_fd)(self.raw)
                        } else {
                            -1
                        }
                    }
                }
            };
            if raw_fd < 0 {
                bail!("failed to export dmabuf fd for plane {idx}");
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            let stride = unsafe {
                match self.lib.bo_get_stride_for_plane {
                    Some(f) => f(self.raw, idx as c_int),
                    None => (self.lib.bo_get_stride)(self.raw),
                }
            };
            let offset = unsafe {
                match self.lib.bo_get_offset {
                    Some(f) => f(self.raw, idx as c_int),
                    None => 0,
                }
            };
            planes.push(DmabufPlane {
                fd,
                plane_idx: idx,
                offset,
                stride,
                modifier: self.modifier,
            });
        }

        Ok(planes)
    }

    /// Map the BO for writing and copy dirty rectangles row-by-row from the CPU shadow framebuffer.
    pub fn upload_rects(
        &self,
        src: &[u32],
        width: u32,
        height: u32,
        rects: &[Rect],
    ) -> Result<()> {
        if width != self.width || height != self.height {
            bail!(
                "buffer dimension mismatch: src {}x{} != bo {}x{}",
                width,
                height,
                self.width,
                self.height
            );
        }
        if rects.is_empty() {
            return Ok(());
        }

        let mut map_stride: u32 = 0;
        let mut map_data: *mut c_void = ptr::null_mut();
        let mapped = unsafe {
            (self.lib.bo_map)(
                self.raw,
                0,
                0,
                self.width,
                self.height,
                GBM_BO_TRANSFER_WRITE,
                &mut map_stride,
                &mut map_data,
            )
        };
        if mapped.is_null() {
            bail!("gbm_bo_map failed for {}x{} BO", self.width, self.height);
        }

        let dst_base = mapped as *mut u8;
        let dst_stride = map_stride as usize;
        let src_stride_px = width as usize;

        for rect in rects {
            let Some(clamped) = rect.clamp(width, height) else {
                continue;
            };
            let rx = clamped.x as usize;
            let ry = clamped.y as usize;
            let rw = clamped.w as usize;
            let rh = clamped.h as usize;

            // Full-width tight stride can be copied in one sequential block.
            if rx == 0 && rw == src_stride_px && dst_stride == rw * 4 && ry + rh <= height as usize
            {
                let start_px = ry * src_stride_px;
                let total_bytes = rh * rw * 4;
                unsafe {
                    let src_ptr = src.as_ptr().add(start_px) as *const u8;
                    let dst_ptr = dst_base.add(ry * dst_stride);
                    ptr::copy_nonoverlapping(src_ptr, dst_ptr, total_bytes);
                }
            } else {
                let row_bytes = rw * 4;
                for row in 0..rh {
                    let y = ry + row;
                    unsafe {
                        let src_ptr = src.as_ptr().add(y * src_stride_px + rx) as *const u8;
                        let dst_ptr = dst_base.add(y * dst_stride + rx * 4);
                        ptr::copy_nonoverlapping(src_ptr, dst_ptr, row_bytes);
                    }
                }
            }
        }

        unsafe {
            (self.lib.bo_unmap)(self.raw, map_data);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourcc_codes_match_drm_definitions() {
        assert_eq!(&DRM_FORMAT_XRGB8888.to_le_bytes(), b"XR24");
        assert_eq!(&DRM_FORMAT_ARGB8888.to_le_bytes(), b"AR24");
    }

    #[test]
    fn libgbm_dynamic_load_and_bo_allocation_when_dri_accessible() {
        let lib = match GbmLib::load() {
            Ok(lib) => lib,
            Err(err) => {
                eprintln!("skipping GBM test (libgbm.so.1 unavailable): {err}");
                return;
            }
        };

        let node = match resolve_render_node(None, None) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("skipping GBM hardware test (no accessible /dev/dri/renderD*): {err}");
                return;
            }
        };

        let dev = GbmDevice::open(lib, node).expect("open GBM device");
        for fourcc in [DRM_FORMAT_XRGB8888, DRM_FORMAT_ARGB8888] {
            let bo = dev
                .create_bo(320, 240, fourcc, &[DRM_FORMAT_MOD_LINEAR])
                .expect("allocate BO");
            assert_eq!(bo.modifier(), DRM_FORMAT_MOD_LINEAR);
            let planes = bo.export_planes().expect("export planes");
            assert!(!planes.is_empty());
            assert_eq!(planes[0].modifier, DRM_FORMAT_MOD_LINEAR);
            assert!(planes[0].stride >= 320 * 4);

            let src = vec![0xFF11_2233u32; 320 * 240];
            bo.upload_rects(&src, 320, 240, &[Rect::new(0, 0, 320, 240)])
                .expect("upload full rect");
        }
    }
}
