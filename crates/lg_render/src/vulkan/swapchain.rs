//! The *swapchain*: a small ring of images owned by the presentation engine (the
//! compositor / display driver), which we take turns drawing into and showing.
//!
//! Each frame: *acquire* an image (which may not be free yet, hence a semaphore), render
//! into it, then *present* it (hand it back to be shown). The swapchain is tied to the
//! window size, so it must be *recreated* when the window is resized or when Vulkan reports
//! it as out of date / suboptimal.

use anyhow::{Context, Result};
use ash::{khr, vk};

use super::device::Device;
use super::instance::Instance;
use super::surface::Surface;

/// How to present images. See [`crate::PresentModePreference`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentMode {
    /// FIFO = vsync: frames queue up and are shown one per display refresh. Always
    /// supported, no tearing, frame rate capped at the refresh rate.
    Fifo,
    /// MAILBOX = "triple buffering": render as fast as possible, the newest finished frame
    /// replaces the queued one. No tearing, lower latency, but burns more power. Falls back
    /// to FIFO if unsupported.
    Mailbox,
}

pub struct Swapchain {
    device: ash::Device,
    pub loader: khr::swapchain::Device,
    pub swapchain: vk::SwapchainKHR,
    /// Owned by the swapchain (we never destroy these images ourselves).
    pub images: Vec<vk::Image>,
    /// One view per image. A *view* describes how to interpret an image (format, which mip
    /// levels / layers); rendering attaches views, not images.
    pub views: Vec<vk::ImageView>,
    /// Signalled when rendering into image `i` is done; presenting image `i` waits on it.
    ///
    /// Why per *image* and not per frame-in-flight? Presentation has no fence telling us
    /// when it has finished waiting on its semaphore. The only guarantee we get is that
    /// once image `i` is acquired again, its previous present (and its wait on
    /// `render_finished[i]`) is done. So indexing by image is the only reuse that is
    /// provably safe (the validation layer flags the per-frame version).
    pub render_finished: Vec<vk::Semaphore>,
    pub extent: vk::Extent2D,
    /// Pixel format of the images (normally `B8G8R8A8_SRGB`). Graphics pipelines that draw
    /// into them (the overlay) must be built for this format.
    pub format: vk::Format,
    /// True if the images were created with `TRANSFER_SRC` usage, i.e. screenshots can
    /// copy the final presented pixels (ray traced frame + overlay) out of them.
    pub readable: bool,
}

impl Swapchain {
    /// Create a swapchain for `surface`. `window_size` is used when the surface lets us
    /// choose the size (Wayland). Pass the previous swapchain as `old` when recreating, so
    /// the driver can reuse resources; the caller destroys `old` afterwards.
    ///
    /// Returns `Ok(None)` if the surface currently has zero area (minimized window).
    pub fn new(
        instance: &Instance,
        device: &Device,
        surface: &Surface,
        window_size: (u32, u32),
        present_mode: PresentMode,
        old: Option<&Swapchain>,
    ) -> Result<Option<Self>> {
        let pd = device.physical;
        // SAFETY: `pd` and `surface` are valid and belong to the same instance.
        let caps = unsafe {
            surface
                .loader
                .get_physical_device_surface_capabilities(pd, surface.surface)
        }?;
        // SAFETY: as above.
        let formats = unsafe {
            surface
                .loader
                .get_physical_device_surface_formats(pd, surface.surface)
        }?;
        // SAFETY: as above.
        let modes = unsafe {
            surface
                .loader
                .get_physical_device_surface_present_modes(pd, surface.surface)
        }?;

        // What the surface allows, for diagnosing presentation problems
        // (`RUST_LOG=lg_render=debug`). The present mode list differs per platform: e.g. on
        // KWin Wayland the NVIDIA driver offers MAILBOX, on X11 it does not.
        log::debug!(
            "Surface: present modes {modes:?}, image count {}..={} (max 0 = unlimited), \
             current extent {}, usage {:?}",
            caps.min_image_count,
            caps.max_image_count,
            if caps.current_extent.width == u32::MAX {
                "chosen by us".to_owned()
            } else {
                format!(
                    "{}x{}",
                    caps.current_extent.width, caps.current_extent.height
                )
            },
            caps.supported_usage_flags
        );

        let extent = choose_extent(&caps, window_size);
        if extent.width == 0 || extent.height == 0 {
            return Ok(None);
        }
        let surface_format = choose_format(&formats);
        let mode = choose_present_mode(&modes, present_mode);

        // We never draw into swapchain images directly: the compute shader writes its own
        // storage image, which is then *blitted* (copied with format conversion) into the
        // swapchain image. That makes the swapchain image a transfer destination, which
        // the surface must allow (it almost always does, but it is optional in the spec)
        // and the format must support as a blit target.
        anyhow::ensure!(
            caps.supported_usage_flags
                .contains(vk::ImageUsageFlags::TRANSFER_DST),
            "the window surface does not allow TRANSFER_DST swapchain images"
        );
        // SAFETY: plain query on a valid physical device.
        let format_props = unsafe {
            instance
                .instance
                .get_physical_device_format_properties(pd, surface_format.format)
        };
        anyhow::ensure!(
            format_props
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::BLIT_DST),
            "swapchain format {:?} cannot be a blit destination",
            surface_format.format
        );

        // TRANSFER_SRC lets screenshots copy the *final* image (overlay included) back to
        // the CPU. Optional: without it, screenshots fall back to the ray traced image.
        let readable = caps
            .supported_usage_flags
            .contains(vk::ImageUsageFlags::TRANSFER_SRC)
            && format_props
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::TRANSFER_SRC);
        let mut usage = vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT;
        if readable {
            usage |= vk::ImageUsageFlags::TRANSFER_SRC;
        }

        // One more image than the minimum, so we rarely wait on the driver to release one.
        // max_image_count == 0 means "no upper limit".
        let mut image_count = caps.min_image_count + 1;
        if caps.max_image_count > 0 {
            image_count = image_count.min(caps.max_image_count);
        }

        // If graphics and present are different queue families, let both use the images
        // without explicit ownership transfers (CONCURRENT). Slightly slower, much simpler.
        let family_indices = [device.families.graphics, device.families.present];
        let (sharing, indices): (_, &[u32]) = if device.families.graphics == device.families.present
        {
            (vk::SharingMode::EXCLUSIVE, &[])
        } else {
            (vk::SharingMode::CONCURRENT, &family_indices)
        };

        // Prefer an opaque window: we never want the desktop showing through.
        let composite_alpha = [
            vk::CompositeAlphaFlagsKHR::OPAQUE,
            vk::CompositeAlphaFlagsKHR::INHERIT,
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
            vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
        ]
        .into_iter()
        .find(|&a| caps.supported_composite_alpha.contains(a))
        .unwrap_or(vk::CompositeAlphaFlagsKHR::OPAQUE);

        let create_info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface.surface)
            .min_image_count(image_count)
            .image_format(surface_format.format)
            .image_color_space(surface_format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            // TRANSFER_DST: we blit the ray traced image into it (checked above).
            // COLOR_ATTACHMENT: the overlay's raster pipeline draws on top of it; the spec
            // guarantees every surface supports it. TRANSFER_SRC (if supported): screenshots.
            .image_usage(usage)
            .image_sharing_mode(sharing)
            .queue_family_indices(indices)
            .pre_transform(caps.current_transform)
            .composite_alpha(composite_alpha)
            .present_mode(mode)
            // We never read back pixels hidden behind other windows.
            .clipped(true)
            .old_swapchain(old.map_or(vk::SwapchainKHR::null(), |o| o.swapchain));

        // The loader needs the instance only to look up the swapchain function pointers.
        let loader = khr::swapchain::Device::new(&instance.instance, &device.device);
        // SAFETY: all handles in `create_info` are valid; `old` (if any) is not yet
        // destroyed. The caller waited for the device to be idle before recreating.
        let swapchain = unsafe { loader.create_swapchain(&create_info, None) }
            .context("vkCreateSwapchainKHR failed")?;

        // Build the struct right away so that `Drop` cleans up if a later step fails.
        let mut this = Self {
            device: device.device.clone(),
            loader,
            swapchain,
            images: Vec::new(),
            views: Vec::new(),
            render_finished: Vec::new(),
            extent,
            format: surface_format.format,
            readable,
        };
        // SAFETY: `swapchain` was just created by this loader.
        this.images = unsafe { this.loader.get_swapchain_images(swapchain) }?;
        for &image in &this.images {
            let view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(surface_format.format)
                .subresource_range(color_subresource_range());
            // SAFETY: `image` belongs to the swapchain and outlives the view (views are
            // destroyed first in `Drop`).
            this.views
                .push(unsafe { this.device.create_image_view(&view_info, None) }?);
            // SAFETY: valid device, default create info.
            this.render_finished.push(unsafe {
                this.device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }?);
        }

        log::info!(
            "Swapchain: {}x{}, {} images, {:?} / {:?}, {:?}",
            extent.width,
            extent.height,
            this.images.len(),
            surface_format.format,
            surface_format.color_space,
            mode
        );
        Ok(Some(this))
    }
}

impl Drop for Swapchain {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping a
        // swapchain, so no command buffer or present operation uses these objects.
        unsafe {
            for &semaphore in &self.render_finished {
                self.device.destroy_semaphore(semaphore, None);
            }
            for &view in &self.views {
                self.device.destroy_image_view(view, None);
            }
            self.loader.destroy_swapchain(self.swapchain, None);
        }
    }
}

/// The subresource range covering a whole single-mip, single-layer color image.
pub fn color_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

/// sRGB format: we write *linear* color values in shaders/clears and the hardware converts
/// them to the non-linear sRGB encoding monitors expect. Getting this wrong makes
/// everything look too dark or washed out.
fn choose_format(formats: &[vk::SurfaceFormatKHR]) -> vk::SurfaceFormatKHR {
    formats
        .iter()
        .copied()
        .find(|f| {
            f.format == vk::Format::B8G8R8A8_SRGB
                && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
        })
        .or_else(|| {
            formats.iter().copied().find(|f| {
                f.format == vk::Format::R8G8B8A8_SRGB
                    && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
        })
        .unwrap_or_else(|| {
            log::warn!(
                "No sRGB surface format, colors may look off: using {:?}",
                formats[0]
            );
            formats[0]
        })
}

fn choose_present_mode(modes: &[vk::PresentModeKHR], wanted: PresentMode) -> vk::PresentModeKHR {
    match wanted {
        PresentMode::Mailbox if modes.contains(&vk::PresentModeKHR::MAILBOX) => {
            vk::PresentModeKHR::MAILBOX
        }
        PresentMode::Mailbox => {
            log::warn!("MAILBOX present mode unsupported, using FIFO (vsync)");
            vk::PresentModeKHR::FIFO
        }
        // FIFO is the only mode the spec guarantees to exist.
        PresentMode::Fifo => vk::PresentModeKHR::FIFO,
    }
}

/// Most platforms dictate the swapchain size (`current_extent`). Wayland instead reports
/// the special value `u32::MAX` and lets us pick, within `min..=max`, so we use the window
/// size.
fn choose_extent(caps: &vk::SurfaceCapabilitiesKHR, window_size: (u32, u32)) -> vk::Extent2D {
    if caps.current_extent.width != u32::MAX {
        return caps.current_extent;
    }
    vk::Extent2D {
        width: window_size
            .0
            .clamp(caps.min_image_extent.width, caps.max_image_extent.width),
        height: window_size
            .1
            .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
    }
}
