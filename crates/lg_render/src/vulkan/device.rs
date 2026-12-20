//! Choosing a GPU (*physical device*) and opening it (*logical device* + *queues*).
//!
//! - A **physical device** is a GPU as Vulkan sees it: we can only *query* it (name, type,
//!   supported features and extensions, queue families).
//! - A **logical device** (`VkDevice`) is our opened session on one physical device, with
//!   the exact features and extensions we asked for turned on. Almost every later Vulkan
//!   object (buffers, images, command pools...) belongs to the logical device.
//! - A **queue** is where we submit work to the GPU. Queues come in *families*; each family
//!   supports some kinds of work (graphics, compute, transfer, presenting to a surface).
//!
//! LightGo requires hardware ray tracing, so a GPU without the RT extensions is rejected
//! even if it could draw our clear color today: better to fail loudly now than later.

use std::ffi::CStr;

use anyhow::{Context, Result};
use ash::{khr, vk};

use super::instance::Instance;
use super::surface::Surface;

/// Device extensions a GPU must support to be accepted.
const REQUIRED_EXTENSIONS: [&CStr; 5] = [
    // Present rendered images to a window.
    khr::swapchain::NAME,
    // Build BVHs (acceleration structures) of our geometry for ray tracing.
    khr::acceleration_structure::NAME,
    // Trace rays from any shader (e.g. shadows/AO from a compute or fragment shader).
    khr::ray_query::NAME,
    // Dedicated ray tracing pipelines (raygen / hit / miss shaders).
    khr::ray_tracing_pipeline::NAME,
    // Required by acceleration_structure (lets the driver build on CPU threads).
    khr::deferred_host_operations::NAME,
];

/// Returned when no GPU meets LightGo's requirements.
#[derive(Debug, thiserror::Error)]
#[error(
    "no suitable GPU found: LightGo needs a Vulkan 1.3 GPU with hardware ray tracing \
     (NVIDIA RTX 20 series or newer, AMD RX 6000 or newer, Intel Arc) that can present to \
     the window. Rejected candidates:\n{rejected}"
)]
pub struct NoSuitableGpuError {
    pub rejected: String,
}

/// Queue family indices we use. Graphics and present are often the same family, but the
/// spec allows them to differ, so we handle both cases.
#[derive(Debug, Clone, Copy)]
pub struct QueueFamilies {
    pub graphics: u32,
    pub present: u32,
}

/// The opened GPU: logical device plus the queues we submit to.
pub struct Device {
    pub device: ash::Device,
    pub physical: vk::PhysicalDevice,
    pub families: QueueFamilies,
    pub graphics_queue: vk::Queue,
    pub present_queue: vk::Queue,
    pub name: String,
    /// Function pointers for `VK_KHR_acceleration_structure` (extension functions are not
    /// part of `ash::Device`; they are loaded separately with `vkGetDeviceProcAddr`).
    pub accel: khr::acceleration_structure::Device,
    /// `minAccelerationStructureScratchOffsetAlignment`: the GPU address of every scratch
    /// buffer handed to an acceleration structure build must be a multiple of this.
    pub min_scratch_alignment: u64,
    /// General hardware limits (max push constant size, max image size, ...).
    pub limits: vk::PhysicalDeviceLimits,
    /// How many sampled images one "update after bind" descriptor set may hold, and one
    /// shader stage may access (the smaller of the two limits): the most textures the
    /// bindless texture array can have (see `textures.rs`).
    pub max_bindless_textures: u32,
}

impl Device {
    /// Pick the best GPU for `surface` and create a logical device on it.
    pub fn new(instance: &Instance, surface: &Surface) -> Result<Self> {
        let (physical, families, name) = pick_physical_device(instance, surface)?;
        let ash_instance = &instance.instance;

        // One queue from each distinct family. Priority (0..1) only matters relative to
        // other queues of the same family; with one queue it is irrelevant.
        let priorities = [1.0_f32];
        let mut unique_families = vec![families.graphics];
        if families.present != families.graphics {
            unique_families.push(families.present);
        }
        let queue_infos: Vec<_> = unique_families
            .iter()
            .map(|&family| {
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family)
                    .queue_priorities(&priorities)
            })
            .collect();

        // Features are opt-in: a feature the GPU supports is still *off* unless we enable
        // it here. They are grouped in structs chained through `p_next`.
        let mut v12 = vk::PhysicalDeviceVulkan12Features::default()
            // Raw GPU pointers to buffers; acceleration structures and RT shaders need them.
            .buffer_device_address(true)
            // "Descriptor indexing" (bindless textures, see textures.rs): an array of
            // textures whose size is only known at run time...
            .runtime_descriptor_array(true)
            // ...indexed with a value that differs between neighboring pixels (each pixel
            // may hit a different material: `nonuniformEXT` in the shader)...
            .shader_sampled_image_array_non_uniform_indexing(true)
            // ...where unused slots may stay empty...
            .descriptor_binding_partially_bound(true)
            // ...new slots may be written while frames using the set are in flight (a
            // glTF imported at run time adds textures without stopping the GPU)...
            .descriptor_binding_sampled_image_update_after_bind(true)
            // ...and the set is allocated with just as many slots as we ask for.
            .descriptor_binding_variable_descriptor_count(true);
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default()
            // Render without VkRenderPass/VkFramebuffer objects.
            .dynamic_rendering(true)
            // Simpler, more explicit barriers and queue submission (vkCmdPipelineBarrier2,
            // vkQueueSubmit2).
            .synchronization2(true)
            // `discard` in a fragment shader compiles to "demote to helper invocation" for
            // Vulkan 1.3 targets (the pixel stops writing but still helps its 2x2 quad
            // compute derivatives): the raster pass's alpha test (docs/learn/18).
            .shader_demote_to_helper_invocation(true);
        let mut accel = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default()
            .acceleration_structure(true);
        let mut ray_query = vk::PhysicalDeviceRayQueryFeaturesKHR::default().ray_query(true);
        let mut rt_pipeline =
            vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default().ray_tracing_pipeline(true);
        // Vulkan 1.0 features: index an *array* of storage images (and of sampled images)
        // with a value that is the same for the whole dispatch (the denoiser picks "this
        // frame's" or "last frame's" copy of an image with a push constant, see
        // `denoise/pass.rs`; the post passes pick their source and destination images
        // that way, see `post/pass.rs`).
        let core = vk::PhysicalDeviceFeatures::default()
            .shader_storage_image_array_dynamic_indexing(true)
            .shader_sampled_image_array_dynamic_indexing(true);
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .features(core)
            .push_next(&mut v12)
            .push_next(&mut v13)
            .push_next(&mut accel)
            .push_next(&mut ray_query)
            .push_next(&mut rt_pipeline);

        let extension_ptrs: Vec<_> = REQUIRED_EXTENSIONS.iter().map(|e| e.as_ptr()).collect();
        let create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&extension_ptrs)
            .push_next(&mut features);

        // SAFETY: `physical` came from this instance; we verified in `pick_physical_device`
        // that every extension and feature requested here is supported. All pointers in
        // `create_info` are valid for the call.
        let device = unsafe { ash_instance.create_device(physical, &create_info, None) }
            .context("vkCreateDevice failed")?;

        // SAFETY: each family/index pair was requested in `queue_infos` (index 0 of each).
        let (graphics_queue, present_queue) = unsafe {
            (
                device.get_device_queue(families.graphics, 0),
                device.get_device_queue(families.present, 0),
            )
        };

        let accel = khr::acceleration_structure::Device::new(ash_instance, &device);

        // Extension properties (limits) are queried like features: chain a struct and let
        // the driver fill it in.
        let mut accel_props = vk::PhysicalDeviceAccelerationStructurePropertiesKHR::default();
        let mut indexing_props = vk::PhysicalDeviceDescriptorIndexingProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default()
            .push_next(&mut accel_props)
            .push_next(&mut indexing_props);
        // SAFETY: valid physical device; the chained struct lives until after the call.
        unsafe { ash_instance.get_physical_device_properties2(physical, &mut props2) };
        let limits = props2.properties.limits;
        let min_scratch_alignment =
            u64::from(accel_props.min_acceleration_structure_scratch_offset_alignment);
        let max_bindless_textures = indexing_props
            .max_descriptor_set_update_after_bind_sampled_images
            .min(indexing_props.max_per_stage_descriptor_update_after_bind_sampled_images);

        log::info!(
            "Logical device created on {name} (graphics family {}, present family {})",
            families.graphics,
            families.present
        );
        Ok(Self {
            device,
            physical,
            families,
            graphics_queue,
            present_queue,
            name,
            accel,
            min_scratch_alignment,
            limits,
            max_bindless_textures,
        })
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle and destroys every child
        // object (swapchain, command pools, semaphores, fences) before this runs.
        unsafe { self.device.destroy_device(None) };
    }
}

/// Look at every GPU, log why each one is accepted or rejected, and return the best.
fn pick_physical_device(
    instance: &Instance,
    surface: &Surface,
) -> Result<(vk::PhysicalDevice, QueueFamilies, String)> {
    // SAFETY: plain query on a valid instance.
    let candidates =
        unsafe { instance.instance.enumerate_physical_devices() }.context("failed to list GPUs")?;
    log::info!("Found {} Vulkan device(s)", candidates.len());

    let mut best: Option<(u32, vk::PhysicalDevice, QueueFamilies, String)> = None;
    let mut rejected = String::new();
    for pd in candidates {
        // SAFETY: `pd` was just returned by this instance.
        let props = unsafe { instance.instance.get_physical_device_properties(pd) };
        let name = props.device_name_as_c_str().map_or_else(
            |_| "<unnamed GPU>".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        let api = format!(
            "{}.{}",
            vk::api_version_major(props.api_version),
            vk::api_version_minor(props.api_version)
        );
        match evaluate(instance, surface, pd, &props) {
            Ok((score, families)) => {
                log::info!(
                    "  GPU candidate '{name}' ({:?}, Vulkan {api}): ACCEPTED, score {score}",
                    props.device_type
                );
                if best.as_ref().is_none_or(|(s, ..)| score > *s) {
                    best = Some((score, pd, families, name));
                }
            }
            Err(reason) => {
                log::info!(
                    "  GPU candidate '{name}' ({:?}, Vulkan {api}): REJECTED, {reason}",
                    props.device_type
                );
                rejected.push_str(&format!("  - {name}: {reason}\n"));
            }
        }
    }

    let (_, pd, families, name) = best.ok_or(NoSuitableGpuError { rejected })?;
    log::info!("Selected GPU: {name}");
    // For crash reports of packaged games (`lg_core::ship`).
    lg_core::ship::set_gpu_name(&name);
    Ok((pd, families, name))
}

/// Return a score (higher is better) if the GPU is usable, or the reason it is not.
fn evaluate(
    instance: &Instance,
    surface: &Surface,
    pd: vk::PhysicalDevice,
    props: &vk::PhysicalDeviceProperties,
) -> std::result::Result<(u32, QueueFamilies), String> {
    let ash_instance = &instance.instance;

    if props.api_version < vk::API_VERSION_1_3 {
        return Err("does not support Vulkan 1.3".into());
    }

    // --- Extensions ---
    // SAFETY: plain query on a valid physical device.
    let available = unsafe { ash_instance.enumerate_device_extension_properties(pd) }
        .map_err(|e| format!("cannot list extensions ({e})"))?;
    let missing: Vec<_> = REQUIRED_EXTENSIONS
        .iter()
        .filter(|req| {
            !available
                .iter()
                .any(|ext| ext.extension_name_as_c_str() == Ok(**req))
        })
        .map(|req| req.to_string_lossy())
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing extension(s): {}", missing.join(", ")));
    }

    // --- Features ---
    // To query features we chain empty structs and let the driver fill them in.
    let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
    let mut accel = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default();
    let mut ray_query = vk::PhysicalDeviceRayQueryFeaturesKHR::default();
    let mut rt_pipeline = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default();
    let core = {
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v12)
            .push_next(&mut v13)
            .push_next(&mut accel)
            .push_next(&mut ray_query)
            .push_next(&mut rt_pipeline);
        // SAFETY: every struct in the chain is valid and lives until after this call.
        unsafe { ash_instance.get_physical_device_features2(pd, &mut features) };
        features.features
    };
    let checks = [
        (
            core.shader_storage_image_array_dynamic_indexing,
            "shaderStorageImageArrayDynamicIndexing",
        ),
        (
            core.shader_sampled_image_array_dynamic_indexing,
            "shaderSampledImageArrayDynamicIndexing",
        ),
        (v13.dynamic_rendering, "dynamicRendering"),
        (v13.synchronization2, "synchronization2"),
        (
            v13.shader_demote_to_helper_invocation,
            "shaderDemoteToHelperInvocation",
        ),
        (v12.buffer_device_address, "bufferDeviceAddress"),
        (v12.runtime_descriptor_array, "runtimeDescriptorArray"),
        (
            v12.shader_sampled_image_array_non_uniform_indexing,
            "shaderSampledImageArrayNonUniformIndexing",
        ),
        (
            v12.descriptor_binding_partially_bound,
            "descriptorBindingPartiallyBound",
        ),
        (
            v12.descriptor_binding_sampled_image_update_after_bind,
            "descriptorBindingSampledImageUpdateAfterBind",
        ),
        (
            v12.descriptor_binding_variable_descriptor_count,
            "descriptorBindingVariableDescriptorCount",
        ),
        (accel.acceleration_structure, "accelerationStructure"),
        (ray_query.ray_query, "rayQuery"),
        (rt_pipeline.ray_tracing_pipeline, "rayTracingPipeline"),
    ];
    let missing: Vec<_> = checks
        .iter()
        .filter(|(supported, _)| *supported == vk::FALSE)
        .map(|(_, name)| *name)
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing feature(s): {}", missing.join(", ")));
    }

    // --- Queue families ---
    let families = find_queue_families(instance, surface, pd)?;

    // --- Score ---
    // Discrete GPUs have their own fast memory and far more compute; on a laptop with an
    // integrated GPU as well, the discrete one must win by a wide margin.
    let score = match props.device_type {
        vk::PhysicalDeviceType::DISCRETE_GPU => 10_000,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 1_000,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 500,
        _ => 100,
    } + u32::from(families.graphics == families.present); // tiny bonus: one queue is simpler
    Ok((score, families))
}

fn find_queue_families(
    instance: &Instance,
    surface: &Surface,
    pd: vk::PhysicalDevice,
) -> std::result::Result<QueueFamilies, String> {
    // SAFETY: plain query on a valid physical device.
    let families = unsafe {
        instance
            .instance
            .get_physical_device_queue_family_properties(pd)
    };

    let supports_present = |index: u32| -> bool {
        // SAFETY: `index` is a valid family index of `pd`; surface belongs to the instance.
        unsafe {
            surface
                .loader
                .get_physical_device_surface_support(pd, index, surface.surface)
        }
        .unwrap_or(false)
    };

    let mut graphics = None;
    let mut present = None;
    for (index, family) in (0u32..).zip(families.iter()) {
        let is_graphics = family.queue_flags.contains(vk::QueueFlags::GRAPHICS);
        let can_present = supports_present(index);
        // Prefer a family that does both: then no ownership transfer between queues.
        if is_graphics && can_present {
            return Ok(QueueFamilies {
                graphics: index,
                present: index,
            });
        }
        if is_graphics && graphics.is_none() {
            graphics = Some(index);
        }
        if can_present && present.is_none() {
            present = Some(index);
        }
    }
    match (graphics, present) {
        (Some(graphics), Some(present)) => Ok(QueueFamilies { graphics, present }),
        (None, _) => Err("no graphics queue family".into()),
        (_, None) => Err("cannot present to this window's surface".into()),
    }
}
