//! The Vulkan *instance*: the connection between our program and the Vulkan loader.
//!
//! Creating an instance is step zero. It is where we say which Vulkan version we target,
//! which *instance extensions* we need (e.g. "create surfaces for X11/Wayland windows") and
//! which *layers* to load. Layers sit between our calls and the driver; the validation layer
//! checks every call against the spec and reports misuse, which in Vulkan would otherwise be
//! undefined behaviour (often a silent glitch or a driver crash).

use std::ffi::{CStr, c_char, c_void};

use anyhow::{Context, Result, bail};
use ash::{ext::debug_utils, vk};
use raw_window_handle::RawDisplayHandle;

/// Validation is on in debug builds only: it is slow, and players do not have the SDK.
const ENABLE_VALIDATION: bool = cfg!(debug_assertions);
const VALIDATION_LAYER: &CStr = c"VK_LAYER_KHRONOS_validation";

/// Owns the loader [`ash::Entry`], the [`ash::Instance`] and (in debug builds) the debug
/// messenger that forwards validation messages to the `log` crate.
pub struct Instance {
    // Field order = drop order of the *Rust* values; the Vulkan objects themselves are
    // destroyed explicitly in `Drop::drop` below, which runs before any field is dropped.
    pub instance: ash::Instance,
    debug: Option<(debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
    /// The loaded Vulkan library. Must stay loaded until the instance is destroyed.
    pub entry: ash::Entry,
}

impl Instance {
    /// Load Vulkan and create an instance able to present to windows of `display`.
    pub fn new(display: RawDisplayHandle) -> Result<Self> {
        // SAFETY: loads the system Vulkan library (libvulkan.so / vulkan-1.dll). We keep
        // `entry` alive in `self` for as long as any Vulkan object exists.
        let entry = unsafe { ash::Entry::load() }.context("failed to load the Vulkan library")?;

        // SAFETY: plain query; `entry` is a valid loader.
        let loader_version =
            unsafe { entry.try_enumerate_instance_version() }?.unwrap_or(vk::API_VERSION_1_0);
        if loader_version < vk::API_VERSION_1_3 {
            bail!(
                "Vulkan loader is version {}.{}, LightGo needs 1.3",
                vk::api_version_major(loader_version),
                vk::api_version_minor(loader_version)
            );
        }

        // The surface extensions depend on the windowing system (Wayland, X11, Win32...).
        let mut extensions: Vec<*const c_char> = ash_window::enumerate_required_extensions(display)
            .context("windowing system not supported by Vulkan")?
            .to_vec();

        let validation = ENABLE_VALIDATION && validation_layer_available(&entry);
        if ENABLE_VALIDATION && !validation {
            log::warn!(
                "Vulkan validation layer not found: install the Vulkan SDK / \
                 vulkan-validation-layers package to get API error checking"
            );
        }
        let mut layers: Vec<*const c_char> = Vec::new();
        if validation {
            layers.push(VALIDATION_LAYER.as_ptr());
            extensions.push(debug_utils::NAME.as_ptr());
        }

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"LightGo")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"LightGo")
            .engine_version(vk::make_api_version(0, 0, 1, 0))
            // The highest Vulkan version we use. 1.3 gives us dynamic rendering and
            // synchronization2 as core features (no render passes, simpler barriers).
            .api_version(vk::API_VERSION_1_3);

        let mut messenger_info = debug_messenger_info();
        let mut create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_layer_names(&layers)
            .enabled_extension_names(&extensions);
        if validation {
            // Chaining the messenger info here also reports problems that happen inside
            // vkCreateInstance / vkDestroyInstance themselves, before/after the real
            // messenger exists.
            create_info = create_info.push_next(&mut messenger_info);
        }

        // SAFETY: every pointer in `create_info` (app info, layer and extension name
        // strings, chained messenger info) is valid for the duration of this call.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .context("vkCreateInstance failed")?;

        let debug = if validation {
            let loader = debug_utils::Instance::new(&entry, &instance);
            // SAFETY: `instance` was created with VK_EXT_debug_utils enabled; the info
            // struct is valid. The messenger is destroyed in `Drop` before the instance.
            let messenger =
                unsafe { loader.create_debug_utils_messenger(&debug_messenger_info(), None) }?;
            Some((loader, messenger))
        } else {
            None
        };

        log::info!(
            "Vulkan instance created (API 1.3, validation {})",
            if validation { "on" } else { "off" }
        );
        Ok(Self {
            instance,
            debug,
            entry,
        })
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the owner (Renderer) drops every child object (device, surface) before
        // this. The messenger was created from this instance and is destroyed first.
        unsafe {
            if let Some((loader, messenger)) = self.debug.take() {
                loader.destroy_debug_utils_messenger(messenger, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

fn validation_layer_available(entry: &ash::Entry) -> bool {
    // SAFETY: plain query on a valid entry.
    let Ok(layers) = (unsafe { entry.enumerate_instance_layer_properties() }) else {
        return false;
    };
    layers
        .iter()
        .any(|l| l.layer_name_as_c_str() == Ok(VALIDATION_LAYER))
}

fn debug_messenger_info() -> vk::DebugUtilsMessengerCreateInfoEXT<'static> {
    vk::DebugUtilsMessengerCreateInfoEXT::default()
        .message_severity(
            vk::DebugUtilsMessageSeverityFlagsEXT::VERBOSE
                | vk::DebugUtilsMessageSeverityFlagsEXT::INFO
                | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING
                | vk::DebugUtilsMessageSeverityFlagsEXT::ERROR,
        )
        .message_type(
            vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
        )
        .pfn_user_callback(Some(debug_callback))
}

/// Called by the validation layer (on whatever thread made the Vulkan call) for every
/// message. We forward it to `log`, so `RUST_LOG` controls what is shown. Validation
/// errors and warnings show up at `error`/`warn` level; INFO/VERBOSE chatter (mostly from
/// the loader) is demoted to `debug`/`trace`.
unsafe extern "system" fn debug_callback(
    severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    kind: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _user_data: *mut c_void,
) -> vk::Bool32 {
    // SAFETY: the layer passes a pointer that is either null or valid for this call; the
    // string accessors check their own pointers for null.
    let (id, message) = unsafe {
        match data.as_ref() {
            Some(d) => (
                d.message_id_name_as_c_str().unwrap_or(c"?"),
                d.message_as_c_str().unwrap_or(c"(no message)"),
            ),
            None => (c"?", c"(no data)"),
        }
    };
    let id = id.to_string_lossy();
    let message = message.to_string_lossy();
    let level = if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR) {
        log::Level::Error
    } else if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::WARNING) {
        log::Level::Warn
    } else if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::INFO) {
        log::Level::Debug
    } else {
        log::Level::Trace
    };
    log::log!(target: "vulkan", level, "[{kind:?}] {id}: {message}");
    // Returning FALSE tells the layer not to abort the Vulkan call that triggered this.
    vk::FALSE
}
