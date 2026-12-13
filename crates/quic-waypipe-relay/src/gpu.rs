use quic_waypipe_core::control::VideoErrorSide;
#[cfg(target_os = "linux")]
use tracing::debug;

/// Vulkan DMABUF and hardware video encode/decode capabilities detected on the current host.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VulkanVideoCapabilities {
    pub has_dmabuf_gpu: bool,
    pub h264_hw_enc: bool,
    pub h264_hw_dec: bool,
    pub av1_hw_enc: bool,
    pub av1_hw_dec: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    None,
    H264,
    Vp9,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedVideoSpec {
    pub codec: VideoCodec,
    /// `Some(true)` = explicitly requested HW (`hw`/`hwenc`), `Some(false)` = explicitly SW (`sw`/`swenc`), `None` = auto.
    pub hw_enc: Option<bool>,
    /// `Some(true)` = explicitly requested HW (`hw`/`hwdec`), `Some(false)` = explicitly SW (`sw`/`swdec`), `None` = auto.
    pub hw_dec: Option<bool>,
}

impl ParsedVideoSpec {
    /// Parse a `waypipe --video` comma-separated specification string (later options supersede earlier ones).
    pub fn parse(spec: &str) -> Self {
        let mut codec = VideoCodec::None;
        let mut hw_enc = None;
        let mut hw_dec = None;

        for token in spec.split(',') {
            match token.trim().to_ascii_lowercase().as_str() {
                "none" => codec = VideoCodec::None,
                "h264" => codec = VideoCodec::H264,
                "vp9" => codec = VideoCodec::Vp9,
                "av1" => codec = VideoCodec::Av1,
                "hw" => {
                    hw_enc = Some(true);
                    hw_dec = Some(true);
                }
                "sw" => {
                    hw_enc = Some(false);
                    hw_dec = Some(false);
                }
                "hwenc" => hw_enc = Some(true),
                "swenc" => hw_enc = Some(false),
                "hwdec" => hw_dec = Some(true),
                "swdec" => hw_dec = Some(false),
                _ => {}
            }
        }

        Self {
            codec,
            hw_enc,
            hw_dec,
        }
    }
}

/// Check whether an explicit hardware `--video` request is unsupported on `side` given `caps`.
/// Returns `Some(reason)` only when hardware encoding/decoding is explicitly requested (`hw`/`hwenc`/`hwdec`)
/// and the host lacks the required Vulkan Video extensions (or uses VP9, which `waypipe` has no HW support for).
pub fn check_video_hw_support(
    spec: &str,
    side: VideoErrorSide,
    caps: VulkanVideoCapabilities,
) -> Option<String> {
    let parsed = ParsedVideoSpec::parse(spec);
    if parsed.codec == VideoCodec::None {
        return None;
    }

    let hw_requested = match side {
        VideoErrorSide::Server => parsed.hw_enc == Some(true),
        VideoErrorSide::Client => parsed.hw_dec == Some(true),
    };
    if !hw_requested {
        return None;
    }

    match (side, parsed.codec) {
        (VideoErrorSide::Server, VideoCodec::H264) if !caps.h264_hw_enc => Some(
            "server GPU lacks Vulkan H.264 hardware encoding (VK_KHR_video_encode_h264)".to_string(),
        ),
        (VideoErrorSide::Server, VideoCodec::Av1) if !caps.av1_hw_enc => Some(
            "server GPU lacks Vulkan AV1 hardware encoding (VK_KHR_video_encode_av1)".to_string(),
        ),
        (VideoErrorSide::Server, VideoCodec::Vp9) => {
            Some("waypipe does not support VP9 hardware encoding".to_string())
        }
        (VideoErrorSide::Client, VideoCodec::H264) if !caps.h264_hw_dec => Some(
            "client GPU lacks Vulkan H.264 hardware decoding (VK_KHR_video_decode_h264)".to_string(),
        ),
        (VideoErrorSide::Client, VideoCodec::Av1) if !caps.av1_hw_dec => Some(
            "client GPU lacks Vulkan AV1 hardware decoding (VK_KHR_video_decode_av1)".to_string(),
        ),
        (VideoErrorSide::Client, VideoCodec::Vp9) => {
            Some("waypipe does not support VP9 hardware decoding".to_string())
        }
        _ => None,
    }
}

/// Detect whether the current host has both an accessible DRM render node (`/dev/dri/renderD*`)
/// and a Vulkan physical device supporting the DMABUF/DRM extensions required by `waypipe`.
pub fn host_supports_waypipe_gpu() -> bool {
    probe_vulkan_video_capabilities().has_dmabuf_gpu
}

/// Probe the current host's `/dev/dri/renderD*` and Vulkan physical devices for DMABUF
/// support and Vulkan Video encode/decode extensions (`H.264`, `AV1`).
#[cfg(target_os = "linux")]
pub fn probe_vulkan_video_capabilities() -> VulkanVideoCapabilities {
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::fs::OpenOptions;
    use std::ptr;

    let has_render_node = std::fs::read_dir("/dev/dri")
        .ok()
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let is_render = name
                    .to_str()
                    .is_some_and(|s| s.starts_with("renderD"));
                is_render
                    && OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(entry.path())
                        .is_ok()
            })
        })
        .unwrap_or(false);

    if !has_render_node {
        debug!("no accessible /dev/dri/renderD* node found");
        return VulkanVideoCapabilities::default();
    }

    const RTLD_NOW: c_int = 2;
    const VK_SUCCESS: i32 = 0;
    const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
    const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
    const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: u32 = 1_000_059_001;
    const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT: u32 = 1_000_353_000;
    const VK_API_VERSION_1_1: u32 = (1 << 22) | (1 << 12);

    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    struct LibGuard(*mut c_void);
    impl Drop for LibGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    dlclose(self.0);
                }
            }
        }
    }

    #[repr(C)]
    struct VkApplicationInfo {
        s_type: u32,
        p_next: *const c_void,
        p_application_name: *const c_char,
        application_version: u32,
        p_engine_name: *const c_char,
        engine_version: u32,
        api_version: u32,
    }

    #[repr(C)]
    struct VkInstanceCreateInfo {
        s_type: u32,
        p_next: *const c_void,
        flags: u32,
        p_application_info: *const VkApplicationInfo,
        enabled_layer_count: u32,
        pp_enabled_layer_names: *const *const c_char,
        enabled_extension_count: u32,
        pp_enabled_extension_names: *const *const c_char,
    }

    #[repr(C)]
    #[derive(Clone)]
    struct VkExtensionProperties {
        extension_name: [c_char; 256],
        spec_version: u32,
    }

    #[repr(C)]
    struct VkPhysicalDeviceDrmPropertiesEXT {
        s_type: u32,
        p_next: *mut c_void,
        has_primary: u32,
        has_render: u32,
        primary_major: i64,
        primary_minor: i64,
        render_major: i64,
        render_minor: i64,
    }

    #[repr(C)]
    struct VkPhysicalDeviceProperties2Padded {
        s_type: u32,
        p_next: *mut c_void,
        _properties_buf: [u64; 256],
    }

    type VkInstance = *mut c_void;
    type VkPhysicalDevice = *mut c_void;
    type PfnVoid = Option<unsafe extern "C" fn()>;
    type PfnVkGetInstanceProcAddr =
        unsafe extern "C" fn(VkInstance, *const c_char) -> PfnVoid;
    type PfnVkCreateInstance =
        unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut VkInstance) -> i32;
    type PfnVkDestroyInstance = unsafe extern "C" fn(VkInstance, *const c_void);
    type PfnVkEnumeratePhysicalDevices =
        unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> i32;
    type PfnVkEnumerateDeviceExtensionProperties = unsafe extern "C" fn(
        VkPhysicalDevice,
        *const c_char,
        *mut u32,
        *mut VkExtensionProperties,
    ) -> i32;
    type PfnVkGetPhysicalDeviceProperties2 =
        unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties2Padded);

    struct InstanceGuard {
        instance: VkInstance,
        destroy: PfnVkDestroyInstance,
    }
    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            if !self.instance.is_null() {
                unsafe {
                    (self.destroy)(self.instance, ptr::null());
                }
            }
        }
    }

    let mut caps = VulkanVideoCapabilities::default();

    unsafe {
        let lib = dlopen(c"libvulkan.so.1".as_ptr(), RTLD_NOW);
        if lib.is_null() {
            debug!("failed to dlopen libvulkan.so.1");
            return caps;
        }
        let _lib_guard = LibGuard(lib);

        let get_proc_sym = dlsym(lib, c"vkGetInstanceProcAddr".as_ptr());
        if get_proc_sym.is_null() {
            return caps;
        }
        let vk_get_instance_proc_addr: PfnVkGetInstanceProcAddr =
            std::mem::transmute(get_proc_sym);

        let Some(create_sym) =
            vk_get_instance_proc_addr(ptr::null_mut(), c"vkCreateInstance".as_ptr())
        else {
            return caps;
        };
        let vk_create_instance: PfnVkCreateInstance = std::mem::transmute(create_sym);

        let app_info = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: ptr::null(),
            p_application_name: c"quic-waypipe".as_ptr(),
            application_version: 1,
            p_engine_name: ptr::null(),
            engine_version: 0,
            api_version: VK_API_VERSION_1_1,
        };
        let create_info = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            p_application_info: &app_info,
            enabled_layer_count: 0,
            pp_enabled_layer_names: ptr::null(),
            enabled_extension_count: 0,
            pp_enabled_extension_names: ptr::null(),
        };

        let mut instance: VkInstance = ptr::null_mut();
        let res = vk_create_instance(&create_info, ptr::null(), &mut instance);
        if res != VK_SUCCESS || instance.is_null() {
            debug!(vk_result = res, "vkCreateInstance failed");
            return caps;
        }

        let Some(destroy_sym) =
            vk_get_instance_proc_addr(instance, c"vkDestroyInstance".as_ptr())
        else {
            return caps;
        };
        let vk_destroy_instance: PfnVkDestroyInstance = std::mem::transmute(destroy_sym);
        let _inst_guard = InstanceGuard {
            instance,
            destroy: vk_destroy_instance,
        };

        let Some(enum_phys_sym) =
            vk_get_instance_proc_addr(instance, c"vkEnumeratePhysicalDevices".as_ptr())
        else {
            return caps;
        };
        let vk_enum_phys: PfnVkEnumeratePhysicalDevices = std::mem::transmute(enum_phys_sym);

        let Some(enum_ext_sym) = vk_get_instance_proc_addr(
            instance,
            c"vkEnumerateDeviceExtensionProperties".as_ptr(),
        ) else {
            return caps;
        };
        let vk_enum_ext: PfnVkEnumerateDeviceExtensionProperties =
            std::mem::transmute(enum_ext_sym);

        let Some(props2_sym) = vk_get_instance_proc_addr(
            instance,
            c"vkGetPhysicalDeviceProperties2".as_ptr(),
        ) else {
            return caps;
        };
        let vk_get_props2: PfnVkGetPhysicalDeviceProperties2 = std::mem::transmute(props2_sym);

        let mut phys_count: u32 = 0;
        let res = vk_enum_phys(instance, &mut phys_count, ptr::null_mut());
        if res != VK_SUCCESS || phys_count == 0 {
            debug!(vk_result = res, phys_count, "no Vulkan physical devices available");
            return caps;
        }

        let mut devs = vec![ptr::null_mut(); phys_count as usize];
        let res = vk_enum_phys(instance, &mut phys_count, devs.as_mut_ptr());
        if res != VK_SUCCESS {
            return caps;
        }
        devs.truncate(phys_count as usize);

        for dev in devs {
            if dev.is_null() {
                continue;
            }
            let mut ext_count: u32 = 0;
            if vk_enum_ext(dev, ptr::null(), &mut ext_count, ptr::null_mut()) != VK_SUCCESS
                || ext_count == 0
            {
                continue;
            }
            let mut exts = vec![
                VkExtensionProperties {
                    extension_name: [0; 256],
                    spec_version: 0,
                };
                ext_count as usize
            ];
            if vk_enum_ext(dev, ptr::null(), &mut ext_count, exts.as_mut_ptr()) != VK_SUCCESS {
                continue;
            }
            exts.truncate(ext_count as usize);

            let has_ext = |target: &[u8]| {
                exts.iter()
                    .any(|e| CStr::from_ptr(e.extension_name.as_ptr()).to_bytes() == target)
            };
            if !(has_ext(b"VK_EXT_external_memory_dma_buf")
                && has_ext(b"VK_EXT_image_drm_format_modifier")
                && has_ext(b"VK_EXT_physical_device_drm"))
            {
                continue;
            }

            let mut drm_props = VkPhysicalDeviceDrmPropertiesEXT {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT,
                p_next: ptr::null_mut(),
                has_primary: 0,
                has_render: 0,
                primary_major: 0,
                primary_minor: 0,
                render_major: 0,
                render_minor: 0,
            };
            let mut props2 = VkPhysicalDeviceProperties2Padded {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                p_next: (&mut drm_props as *mut VkPhysicalDeviceDrmPropertiesEXT).cast(),
                _properties_buf: [0; 256],
            };
            vk_get_props2(dev, &mut props2);
            if drm_props.has_render != 0 {
                caps.has_dmabuf_gpu = true;
                let has_video_base = has_ext(b"VK_KHR_video_queue")
                    && has_ext(b"VK_KHR_video_maintenance1")
                    && has_ext(b"VK_KHR_sampler_ycbcr_conversion");
                if has_video_base {
                    if has_ext(b"VK_KHR_video_encode_queue") {
                        caps.h264_hw_enc |= has_ext(b"VK_KHR_video_encode_h264");
                        caps.av1_hw_enc |= has_ext(b"VK_KHR_video_encode_av1");
                    }
                    if has_ext(b"VK_KHR_video_decode_queue") {
                        caps.h264_hw_dec |= has_ext(b"VK_KHR_video_decode_h264");
                        caps.av1_hw_dec |= has_ext(b"VK_KHR_video_decode_av1");
                    }
                }
            }
        }
    }

    caps
}

#[cfg(not(target_os = "linux"))]
pub fn probe_vulkan_video_capabilities() -> VulkanVideoCapabilities {
    VulkanVideoCapabilities::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parsed_video_spec_precedence() {
        let p = ParsedVideoSpec::parse("h264,hw,bpf=250000");
        assert_eq!(p.codec, VideoCodec::H264);
        assert_eq!(p.hw_enc, Some(true));
        assert_eq!(p.hw_dec, Some(true));

        let p2 = ParsedVideoSpec::parse("h264,hwenc,swdec,bpf=350000");
        assert_eq!(p2.codec, VideoCodec::H264);
        assert_eq!(p2.hw_enc, Some(true));
        assert_eq!(p2.hw_dec, Some(false));

        let p3 = ParsedVideoSpec::parse("av1,hw,sw");
        assert_eq!(p3.codec, VideoCodec::Av1);
        assert_eq!(p3.hw_enc, Some(false));
        assert_eq!(p3.hw_dec, Some(false));

        let p4 = ParsedVideoSpec::parse("h264,none");
        assert_eq!(p4.codec, VideoCodec::None);
    }

    #[test]
    fn test_check_video_hw_support() {
        let no_hw = VulkanVideoCapabilities {
            has_dmabuf_gpu: true,
            h264_hw_enc: false,
            h264_hw_dec: false,
            av1_hw_enc: false,
            av1_hw_dec: false,
        };
        let full_hw = VulkanVideoCapabilities {
            has_dmabuf_gpu: true,
            h264_hw_enc: true,
            h264_hw_dec: true,
            av1_hw_enc: true,
            av1_hw_dec: true,
        };

        // Explicit hw without capability triggers on both sides.
        assert!(check_video_hw_support("h264,hw", VideoErrorSide::Server, no_hw).is_some());
        assert!(check_video_hw_support("h264,hw", VideoErrorSide::Client, no_hw).is_some());
        assert!(check_video_hw_support("av1,hw", VideoErrorSide::Server, no_hw).is_some());
        assert!(check_video_hw_support("av1,hw", VideoErrorSide::Client, no_hw).is_some());

        // Asymmetric hwenc,swdec only checks server enc.
        assert!(
            check_video_hw_support("h264,hwenc,swdec", VideoErrorSide::Server, no_hw).is_some()
        );
        assert!(
            check_video_hw_support("h264,hwenc,swdec", VideoErrorSide::Client, no_hw).is_none()
        );
        assert!(
            check_video_hw_support("h264,hwenc,swdec", VideoErrorSide::Server, full_hw).is_none()
        );

        // Asymmetric swenc,hwdec only checks client dec.
        assert!(
            check_video_hw_support("h264,swenc,hwdec", VideoErrorSide::Server, no_hw).is_none()
        );
        assert!(
            check_video_hw_support("h264,swenc,hwdec", VideoErrorSide::Client, no_hw).is_some()
        );

        // VP9 has no HW support in waypipe even on full_hw.
        assert!(check_video_hw_support("vp9,hw", VideoErrorSide::Server, full_hw).is_some());
        assert!(check_video_hw_support("vp9,hw", VideoErrorSide::Client, full_hw).is_some());

        // sw, auto (no hw/sw flag), and none do not trigger HW unsupported error.
        assert!(check_video_hw_support("h264,sw", VideoErrorSide::Server, no_hw).is_none());
        assert!(check_video_hw_support("h264", VideoErrorSide::Server, no_hw).is_none());
        assert!(check_video_hw_support("none", VideoErrorSide::Server, no_hw).is_none());
        assert!(check_video_hw_support("h264,hw", VideoErrorSide::Server, full_hw).is_none());
        assert!(check_video_hw_support("av1,hw", VideoErrorSide::Client, full_hw).is_none());
    }
}
