//! Acceleration structures: the data structures the GPU's ray tracing cores search.
//!
//! Testing a ray against every triangle of a scene would be hopeless. Instead the driver
//! builds a *BVH* (bounding volume hierarchy: nested boxes around groups of triangles), so
//! a ray only visits the few boxes it actually passes through. Vulkan calls these
//! **acceleration structures** (AS) and splits them into two levels:
//!
//! - **BLAS** (bottom level): the triangles of *one mesh*, in the mesh's own local space.
//!   Expensive to build, so built once at load time ([`build_blas`]).
//! - **TLAS** (top level): a list of **instances**. Each instance = "this BLAS, placed with
//!   this 3x4 transform". Cheap to build, so rebuilt every frame as things move
//!   ([`FrameTlas::record_build`]). One BLAS can be instanced many times (100 identical
//!   crates = 1 BLAS + 100 instances).
//!
//! Shaders only ever see the TLAS; the ray tracing hardware walks TLAS -> instance -> BLAS.
//!
//! Building an AS needs three buffers: the *inputs* (vertices/indices, or the instance list),
//! the *storage* for the finished AS, and a temporary **scratch** buffer the driver uses
//! as working memory during the build. All three are passed as raw **device addresses**
//! (GPU pointers, see `memory::Buffer::device_address`), not as buffer handles.
//!
//! **Without ray tracing** (`Device::ray_tracing` is `None`, docs/learn/32) none of this is
//! built. Only the *list* of instances stays ([`FrameTlas`] is then just that buffer): the
//! raster path's shading reads each instance's matrix and mesh index from it, as plain data.

use anyhow::{Context, Result};
use ash::vk;
use lg_math::Mat4;

use super::device::Device;
use super::memory::{Buffer, GpuAllocator, MemoryLocation, align_up, one_time_submit};

/// An acceleration structure plus the buffer that stores it.
///
/// Unlike images, an AS does not get memory bound to it: it is created *inside* a range
/// of an ordinary buffer with `ACCELERATION_STRUCTURE_STORAGE_KHR` usage.
pub struct AccelerationStructure {
    loader: ash::khr::acceleration_structure::Device,
    pub handle: vk::AccelerationStructureKHR,
    /// GPU address of the AS. A TLAS instance refers to its BLAS by this address.
    pub device_address: vk::DeviceAddress,
    /// Declared last so it is dropped after the AS handle is destroyed (see `Drop`).
    _buffer: Buffer,
}

impl AccelerationStructure {
    /// Create an (unbuilt) AS of `size` bytes. Building it fills in the contents.
    fn new(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        ty: vk::AccelerationStructureTypeKHR,
        size: vk::DeviceSize,
    ) -> Result<Self> {
        let accel = &device.require_ray_tracing()?.accel;
        let buffer = Buffer::new(
            device,
            allocator,
            name,
            size,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
            MemoryLocation::GpuOnly,
        )?;
        let info = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(buffer.buffer)
            .offset(0) // must be a multiple of 256; 0 trivially is
            .size(size)
            .ty(ty);
        // SAFETY: the buffer has ACCELERATION_STRUCTURE_STORAGE usage, is bound to memory
        // and at least `size` bytes large; the accelerationStructure feature is enabled
        // (`accel` only exists then).
        let handle = unsafe { accel.create_acceleration_structure(&info, None) }
            .with_context(|| format!("vkCreateAccelerationStructureKHR failed for '{name}'"))?;
        // SAFETY: `handle` is a valid AS created just above.
        let device_address = unsafe {
            accel.get_acceleration_structure_device_address(
                &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                    .acceleration_structure(handle),
            )
        };
        Ok(Self {
            loader: accel.clone(),
            handle,
            device_address,
            _buffer: buffer,
        })
    }
}

impl Drop for AccelerationStructure {
    fn drop(&mut self) {
        // SAFETY: owners drop an AS only once no GPU work uses it. The storage buffer is a
        // field and is dropped after this, so the AS never outlives its memory.
        unsafe {
            self.loader
                .destroy_acceleration_structure(self.handle, None);
        }
    }
}

/// Triangle mesh input for [`build_blas`]: GPU buffers already holding the data.
///
/// Positions must be three `f32` (x, y, z) at the *start* of each vertex; any other
/// per-vertex data (normals, UVs...) may follow, `vertex_stride` skips over it. So the
/// same vertex buffer can later feed both ray tracing and shading.
pub struct TriangleMesh<'a> {
    /// Needs `SHADER_DEVICE_ADDRESS | ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR`.
    pub vertices: &'a Buffer,
    pub vertex_count: u32,
    pub vertex_stride: vk::DeviceSize,
    /// `u32` indices, three per triangle. Same usage flags as `vertices`.
    pub indices: &'a Buffer,
    pub index_count: u32,
    /// `true`: every triangle is solid, rays accept a hit right away (fast path).
    /// `false`: the material is alpha tested; ray queries report each hit as a
    /// *candidate* the shader confirms or rejects (holes in leaves, fences).
    pub opaque: bool,
}

/// Build a BLAS for one triangle mesh. Blocks until the GPU has finished building.
///
/// The mesh buffers must be fully written (e.g. by `Buffer::new_with_data`) before this
/// is called; they may be dropped afterwards, as the BLAS keeps its own copy of the
/// geometry in its internal format.
///
/// # Errors
/// If the mesh is empty or malformed, on a failed allocation, or on a device without ray
/// tracing.
pub fn build_blas(
    device: &Device,
    allocator: &GpuAllocator,
    name: &str,
    mesh: &TriangleMesh<'_>,
) -> Result<AccelerationStructure> {
    anyhow::ensure!(
        mesh.index_count.is_multiple_of(3) && mesh.vertex_count > 0,
        "BLAS '{name}': need a non-empty vertex list and whole triangles"
    );
    let accel = &device.require_ray_tracing()?.accel;
    let triangle_count = mesh.index_count / 3;

    let triangles = vk::AccelerationStructureGeometryTrianglesDataKHR::default()
        .vertex_format(vk::Format::R32G32B32_SFLOAT)
        .vertex_data(vk::DeviceOrHostAddressConstKHR {
            device_address: mesh.vertices.device_address,
        })
        .vertex_stride(mesh.vertex_stride)
        // The highest vertex index any triangle uses (lets the driver bound its reads).
        .max_vertex(mesh.vertex_count - 1)
        .index_type(vk::IndexType::UINT32)
        .index_data(vk::DeviceOrHostAddressConstKHR {
            device_address: mesh.indices.device_address,
        });
    let geometry = [vk::AccelerationStructureGeometryKHR::default()
        .geometry_type(vk::GeometryTypeKHR::TRIANGLES)
        .geometry(vk::AccelerationStructureGeometryDataKHR { triangles })
        // OPAQUE: no any-hit/alpha test for these triangles, so the hardware can accept a
        // hit immediately. Much faster. Alpha-tested (MASK) materials clear it: their
        // hits come back to the shader as candidates to alpha test (rt_scene.comp).
        .flags(if mesh.opaque {
            vk::GeometryFlagsKHR::OPAQUE
        } else {
            vk::GeometryFlagsKHR::empty()
        })];

    let mut build_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
        // Static meshes are built once and traced millions of times: spend build time
        // to get a better BVH.
        .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
        .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
        .geometries(&geometry);

    // Ask the driver how big the AS and the scratch memory must be for this geometry.
    let sizes = build_sizes(accel, &build_info, triangle_count);
    let blas = AccelerationStructure::new(
        device,
        allocator,
        name,
        vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL,
        sizes.acceleration_structure_size,
    )?;
    // Scratch is only needed during the build; it is freed when this function returns.
    let scratch = ScratchBuffer::new(
        device,
        allocator,
        &format!("{name} (scratch)"),
        sizes.build_scratch_size,
    )?;

    build_info = build_info
        .dst_acceleration_structure(blas.handle)
        .scratch_data(vk::DeviceOrHostAddressKHR {
            device_address: scratch.address,
        });
    // One range per geometry: how many triangles, starting where in the buffers.
    let ranges = [vk::AccelerationStructureBuildRangeInfoKHR::default()
        .primitive_count(triangle_count)
        .primitive_offset(0)
        .first_vertex(0)];

    one_time_submit(device, |cmd| {
        // The vertex/index buffers were filled by copy commands in an earlier submission.
        // A barrier's first scope includes *all* earlier commands on the queue, earlier
        // submissions too, so this makes those copies visible to the build's reads.
        // (The spec says build inputs are read with SHADER_READ access in the
        // ACCELERATION_STRUCTURE_BUILD stage.)
        let before = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::ACCELERATION_STRUCTURE_BUILD_KHR)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)];
        // Later TLAS builds (in later submissions) read this BLAS: make our writes to it
        // visible to them.
        let after = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ACCELERATION_STRUCTURE_BUILD_KHR)
            .src_access_mask(vk::AccessFlags2::ACCELERATION_STRUCTURE_WRITE_KHR)
            .dst_stage_mask(
                vk::PipelineStageFlags2::ACCELERATION_STRUCTURE_BUILD_KHR
                    | vk::PipelineStageFlags2::COMPUTE_SHADER,
            )
            .dst_access_mask(vk::AccessFlags2::ACCELERATION_STRUCTURE_READ_KHR)];
        // SAFETY: every buffer and the AS outlive the submission (`one_time_submit` waits
        // for it); addresses and sizes come from the driver's own size query.
        unsafe {
            device.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(&before),
            );
            accel.cmd_build_acceleration_structures(cmd, &[build_info], &[&ranges]);
            device
                .device
                .cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().memory_barriers(&after));
        }
    })
    .with_context(|| format!("failed to build BLAS '{name}'"))?;

    log::info!(
        "Built BLAS '{name}': {triangle_count} triangle(s), {} bytes (scratch {} bytes)",
        sizes.acceleration_structure_size,
        sizes.build_scratch_size
    );
    Ok(blas)
}

/// One TLAS instance: `blas` placed in the world with `transform` (local -> world).
///
/// `custom_index` (24 bits) is readable in shaders (`rayQueryGetIntersectionInstanceCustomIndexEXT`),
/// e.g. to look up the material of what was hit.
///
/// `blas` is `None` without ray tracing. The entry is then never given to the driver: it is
/// our own list of "which mesh, where", which happens to use the TLAS's 64-byte format, so
/// that the shader and the CPU code are the same with and without ray tracing.
#[must_use]
pub fn instance(
    blas: Option<&AccelerationStructure>,
    transform: Mat4,
    custom_index: u32,
) -> vk::AccelerationStructureInstanceKHR {
    // Vulkan wants a 3x4 *row-major* matrix (the last row of an affine matrix is always
    // 0 0 0 1, so it is left out). glam stores matrices column-major, so transpose first:
    // then the first 12 floats are the first three rows.
    let rows = transform.transpose().to_cols_array();
    let mut matrix = [0.0; 12];
    matrix.copy_from_slice(&rows[..12]);
    vk::AccelerationStructureInstanceKHR {
        transform: vk::TransformMatrixKHR { matrix },
        // Mask 0xFF: visible to every ray (a ray's cull mask is ANDed with this).
        instance_custom_index_and_mask: vk::Packed24_8::new(custom_index, 0xFF),
        // SBT offset is for RT pipelines only (we use ray queries). Facing-cull disabled:
        // triangles are hit from both sides (the shader flips back-face normals). Culling
        // back faces would also let shadow rays slip out through the back of thin walls.
        instance_shader_binding_table_record_offset_and_flags: vk::Packed24_8::new(
            0,
            // The flags field is 8 bits wide; this flag's raw value (0x1) fits.
            vk::GeometryInstanceFlagsKHR::TRIANGLE_FACING_CULL_DISABLE.as_raw() as u8,
        ),
        acceleration_structure_reference: vk::AccelerationStructureReferenceKHR {
            device_handle: blas.map_or(0, |b| b.device_address),
        },
    }
}

/// A TLAS with its instance buffer and scratch memory, rebuilt every frame.
///
/// Why one per frame in flight? With 2 frames in flight the GPU may still be tracing rays
/// against frame N's TLAS while the CPU writes frame N+1's instance list. Writing into a
/// buffer the GPU is reading is a data race, so the instance buffer must be per frame.
/// The TLAS and scratch could in principle be shared (all GPU work runs in order on one
/// queue, so barriers alone would serialize it), but keeping the whole set per frame keeps
/// each frame independent and leaves room to overlap frames later. They are tiny anyway.
pub struct FrameTlas {
    /// The TLAS itself; `None` without ray tracing.
    built: Option<TlasStorage>,
    /// Host-visible array of `VkAccelerationStructureInstanceKHR`, rewritten every frame.
    instances: Buffer,
    max_instances: u32,
}

/// What building a TLAS needs besides its input.
struct TlasStorage {
    accel: AccelerationStructure,
    scratch: ScratchBuffer,
}

impl FrameTlas {
    /// The TLAS to bind in shaders that trace rays; `None` without ray tracing.
    pub fn handle(&self) -> Option<vk::AccelerationStructureKHR> {
        self.built.as_ref().map(|b| b.accel.handle)
    }

    /// GPU address of the instance array (`VkAccelerationStructureInstanceKHR[]`): the
    /// raster path's shading pass reads instance transforms and mesh indices from it.
    pub fn instances_address(&self) -> vk::DeviceAddress {
        self.instances.device_address
    }

    /// Create an (unbuilt) TLAS that can hold up to `max_instances` instances (without ray
    /// tracing: only its instance buffer).
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        max_instances: u32,
    ) -> Result<Self> {
        let instance_size = size_of::<vk::AccelerationStructureInstanceKHR>() as u64;
        // Shaders read the buffer by address either way; only the build needs the flag of
        // the ray tracing extension (which must not appear where it is not enabled).
        let mut usage = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS;
        if device.ray_tracing.is_some() {
            usage |= vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR;
        }
        let instances = Buffer::new(
            device,
            allocator,
            &format!("{name} instances"),
            instance_size * u64::from(max_instances.max(1)),
            usage,
            MemoryLocation::CpuToGpu,
        )?;
        // The spec requires the instance array address to be 16-byte aligned. Buffer
        // memory alignment always satisfies this in practice; check rather than assume.
        anyhow::ensure!(
            instances.device_address % 16 == 0,
            "TLAS instance buffer is not 16-byte aligned"
        );

        let Some(ray_tracing) = &device.ray_tracing else {
            return Ok(Self {
                built: None,
                instances,
                max_instances,
            });
        };
        // Size the TLAS for the worst case; building with fewer instances is allowed.
        let geometry = [tlas_geometry(instances.device_address)];
        let build_info = tlas_build_info(&geometry);
        let sizes = build_sizes(&ray_tracing.accel, &build_info, max_instances);
        let accel = AccelerationStructure::new(
            device,
            allocator,
            name,
            vk::AccelerationStructureTypeKHR::TOP_LEVEL,
            sizes.acceleration_structure_size,
        )?;
        let scratch = ScratchBuffer::new(
            device,
            allocator,
            &format!("{name} (scratch)"),
            sizes.build_scratch_size,
        )?;
        Ok(Self {
            built: Some(TlasStorage { accel, scratch }),
            instances,
            max_instances,
        })
    }

    /// Write `instances` and record commands that rebuild the TLAS from them, followed by a
    /// barrier that makes the result visible to ray queries in compute shaders. Without ray
    /// tracing it only writes the list.
    ///
    /// The caller must have waited for the fence of the frame that last used this TLAS
    /// (we overwrite its instance buffer from the CPU right away).
    pub fn record_build(
        &mut self,
        device: &Device,
        cmd: vk::CommandBuffer,
        instances: &[vk::AccelerationStructureInstanceKHR],
    ) -> Result<()> {
        let count = u32::try_from(instances.len()).unwrap_or(u32::MAX);
        anyhow::ensure!(
            count <= self.max_instances,
            "{count} TLAS instances exceed the capacity of {}",
            self.max_instances
        );
        // Plain CPU write into mapped memory; vkQueueSubmit makes it visible to the GPU.
        self.instances.write(0, instances)?;
        let Some(built) = &self.built else {
            return Ok(());
        };
        let accel = &device.require_ray_tracing()?.accel;

        let geometry = [tlas_geometry(self.instances.device_address)];
        let build_info = tlas_build_info(&geometry)
            .dst_acceleration_structure(built.accel.handle)
            .scratch_data(vk::DeviceOrHostAddressKHR {
                device_address: built.scratch.address,
            });
        let ranges = [vk::AccelerationStructureBuildRangeInfoKHR::default().primitive_count(count)];

        // Before the build: this TLAS and its scratch were last used 2 frames ago (built,
        // then read by the compute shader). The fence wait already proved that work done,
        // but the GPU memory model still wants an explicit dependency for the
        // write-after-write (scratch, TLAS) and write-after-read (TLAS) hazards. It is
        // essentially free here, and keeps the synchronization validation layer happy.
        let before = [vk::MemoryBarrier2::default()
            .src_stage_mask(
                vk::PipelineStageFlags2::ACCELERATION_STRUCTURE_BUILD_KHR
                    | vk::PipelineStageFlags2::COMPUTE_SHADER,
            )
            .src_access_mask(vk::AccessFlags2::ACCELERATION_STRUCTURE_WRITE_KHR)
            .dst_stage_mask(vk::PipelineStageFlags2::ACCELERATION_STRUCTURE_BUILD_KHR)
            .dst_access_mask(
                vk::AccessFlags2::ACCELERATION_STRUCTURE_READ_KHR
                    | vk::AccessFlags2::ACCELERATION_STRUCTURE_WRITE_KHR,
            )];
        // After the build: the compute shader's ray queries must not start before the
        // build has finished, and must see the freshly written TLAS memory.
        // (build stage, AS write) -> (compute stage, AS read).
        let after = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ACCELERATION_STRUCTURE_BUILD_KHR)
            .src_access_mask(vk::AccessFlags2::ACCELERATION_STRUCTURE_WRITE_KHR)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::ACCELERATION_STRUCTURE_READ_KHR)];

        // SAFETY: `cmd` is recording; the TLAS, scratch and instance buffers live as long
        // as `self`, which the renderer keeps until the GPU is idle; sizes were queried for
        // `max_instances >= count`.
        unsafe {
            device.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(&before),
            );
            accel.cmd_build_acceleration_structures(cmd, &[build_info], &[&ranges]);
            device
                .device
                .cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().memory_barriers(&after));
        }
        Ok(())
    }
}

/// The single "instances" geometry of a TLAS, reading the instance array at `address`.
fn tlas_geometry(address: vk::DeviceAddress) -> vk::AccelerationStructureGeometryKHR<'static> {
    vk::AccelerationStructureGeometryKHR::default()
        .geometry_type(vk::GeometryTypeKHR::INSTANCES)
        .geometry(vk::AccelerationStructureGeometryDataKHR {
            instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                // false: `address` points at the instances themselves, not at pointers.
                .array_of_pointers(false)
                .data(vk::DeviceOrHostAddressConstKHR {
                    device_address: address,
                }),
        })
}

fn tlas_build_info<'a>(
    geometry: &'a [vk::AccelerationStructureGeometryKHR<'a>],
) -> vk::AccelerationStructureBuildGeometryInfoKHR<'a> {
    vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
        // A TLAS of a few instances builds in microseconds either way; fast trace still
        // pays off because every pixel traverses it.
        .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
        // BUILD from scratch every frame. UPDATE (a "refit": keep the tree, just recompute
        // the boxes) is cheaper but needs ALLOW_UPDATE, an unchanged instance *count*, and
        // its tree gets worse as things move. A TLAS of a few hundred instances rebuilds in
        // microseconds, and our instance count changes as players come and go, so a full
        // build is both simpler and fast enough. Refit pays off for big BLASes (skinned
        // characters), not for a TLAS this size. See docs/learn/05.
        .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
        .geometries(geometry)
}

/// How much memory the driver needs for the AS described by `info` with `primitive_count`
/// triangles (BLAS) or instances (TLAS) in its single geometry.
fn build_sizes(
    accel: &ash::khr::acceleration_structure::Device,
    info: &vk::AccelerationStructureBuildGeometryInfoKHR<'_>,
    primitive_count: u32,
) -> vk::AccelerationStructureBuildSizesInfoKHR<'static> {
    let mut sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
    // SAFETY: `info` describes one geometry and we pass one primitive count; only the
    // geometry types/counts/flags are read (addresses may still be placeholders).
    unsafe {
        accel.get_acceleration_structure_build_sizes(
            vk::AccelerationStructureBuildTypeKHR::DEVICE,
            info,
            &[primitive_count],
            &mut sizes,
        );
    }
    sizes
}

/// Scratch memory for AS builds, with its address aligned as the device requires.
///
/// `minAccelerationStructureScratchOffsetAlignment` (128 on NVIDIA) can be larger than the
/// alignment the buffer's memory happens to get. So we allocate `alignment` extra bytes
/// and round the address up: the aligned range then always fits inside the buffer.
struct ScratchBuffer {
    _buffer: Buffer,
    address: vk::DeviceAddress,
}

impl ScratchBuffer {
    fn new(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        size: vk::DeviceSize,
    ) -> Result<Self> {
        let alignment = device.require_ray_tracing()?.min_scratch_alignment;
        let buffer = Buffer::new(
            device,
            allocator,
            name,
            size.max(1) + alignment,
            // The spec requires STORAGE_BUFFER usage for scratch memory.
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
            MemoryLocation::GpuOnly,
        )?;
        let address = align_up(buffer.device_address, alignment);
        Ok(Self {
            _buffer: buffer,
            address,
        })
    }
}
