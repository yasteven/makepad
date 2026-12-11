//! Persistent attachment readback for a caller-owned offscreen render worker.
use super::*;

const MAX_READBACK_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct NativeOffscreenReadback {
    device: ash::Device,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    buffer: Option<VulkanBuffer>,
    released: bool,
}

impl CxVulkan {
    pub(crate) fn offscreen_is_hardware(&self) -> bool {
        unsafe { self.instance.get_physical_device_properties(self.physical_device).device_type != vk::PhysicalDeviceType::CPU }
    }
}

impl NativeOffscreenReadback {
    pub(crate) fn new(gpu: &CxVulkan) -> Result<Self, String> {
        let mut readback = Self { device: gpu.device.clone(), pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(), fence: vk::Fence::null(), buffer: None, released: false };
        unsafe {
            readback.pool = gpu.device.create_command_pool(&vk::CommandPoolCreateInfo::default()
                .queue_family_index(gpu.queue_family_index)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
                .map_err(|e| format!("Offscreen readback command pool: {e:?}"))?;
            readback.command = gpu.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default()
                .command_pool(readback.pool).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1))
                .map_err(|e| format!("Offscreen readback command buffer: {e:?}"))?[0];
            readback.fence = gpu.device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)
                .map_err(|e| format!("Offscreen readback fence: {e:?}"))?;
        }
        Ok(readback)
    }

    pub(crate) fn read(&mut self, gpu: &mut CxVulkan, id: TextureId) -> Result<crate::native_offscreen::OffscreenFrame, String> {
        if self.released || self.fence == vk::Fence::null() { return Err("Offscreen readback device is closed".into()); }
        let texture = gpu.textures.get(&CxVulkan::texture_key(id)).ok_or("Offscreen texture has not rendered")?;
        let (width, height, image, format, layout) = (texture.width, texture.height, texture.image, texture.format, texture.layout);
        if texture.layers != 1 || !texture.owns_image || width == 0 || height == 0
            || !matches!(format, vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB)
            || layout == vk::ImageLayout::UNDEFINED {
            return Err("Offscreen readback needs a rendered, owned RGBA8/BGRA8 2D attachment".into());
        }
        let size = width as u64 * height as u64 * 4;
        if size > MAX_READBACK_BYTES { return Err("Offscreen attachment exceeds 64 MiB readback budget".into()); }
        unsafe {
            self.device.wait_for_fences(&[self.fence], true, FRAME_FENCE_WAIT_NS)
                .map_err(|e| format!("Offscreen previous readback: {e:?}"))?;
        }
        if self.buffer.as_ref().is_none_or(|buffer| buffer.size < size) {
            let next = gpu.create_host_buffer(vk::BufferUsageFlags::TRANSFER_DST, size)?;
            if let Some(previous) = self.buffer.replace(next) { gpu.destroy_buffer(previous); }
        }
        let buffer = self.buffer.as_ref().unwrap();
        unsafe {
            self.device.reset_command_buffer(self.command, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("Offscreen reset readback: {e:?}"))?;
            self.device.begin_command_buffer(self.command, &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))
                .map_err(|e| format!("Offscreen begin readback: {e:?}"))?;
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR)
                .base_mip_level(0).level_count(1).base_array_layer(0).layer_count(1);
            let (stage, access) = CxVulkan::layout_stage_access(layout);
            let to_copy = vk::ImageMemoryBarrier::default().src_access_mask(access).dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(layout).new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image).subresource_range(range);
            self.device.cmd_pipeline_barrier(self.command, stage, vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(), &[], &[], &[to_copy]);
            let copy = vk::BufferImageCopy::default().image_subresource(vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR).mip_level(0).base_array_layer(0).layer_count(1))
                .image_extent(vk::Extent3D { width, height, depth: 1 });
            self.device.cmd_copy_image_to_buffer(self.command, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buffer.buffer, &[copy]);
            let restore = vk::ImageMemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_READ).dst_access_mask(access)
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL).new_layout(layout)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image).subresource_range(range);
            let to_host = vk::BufferMemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ).src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED).buffer(buffer.buffer).offset(0).size(size);
            self.device.cmd_pipeline_barrier(self.command, vk::PipelineStageFlags::TRANSFER,
                stage | vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &[], &[to_host], &[restore]);
            self.device.end_command_buffer(self.command).map_err(|e| format!("Offscreen end readback: {e:?}"))?;
            self.device.reset_fences(&[self.fence]).map_err(|e| format!("Offscreen reset fence: {e:?}"))?;
            let commands = [self.command];
            if let Err(error) = self.device.queue_submit(gpu.queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)], self.fence) {
                // An unsuccessful submission cannot signal the reset fence.
                self.device.destroy_fence(self.fence, None);
                self.fence = vk::Fence::null();
                self.fence = self.device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)
                    .map_err(|e| format!("Offscreen restore fence after failed submit: {e:?}"))?;
                return Err(format!("Offscreen submit readback: {error:?}"));
            }
            self.device.wait_for_fences(&[self.fence], true, FRAME_FENCE_WAIT_NS)
                .map_err(|e| format!("Offscreen readback timeout/device error: {e:?}"))?;
            let address = self.device.map_memory(buffer.memory, 0, size, vk::MemoryMapFlags::empty())
                .map_err(|e| format!("Offscreen map readback: {e:?}"))?;
            let mut rgba = std::slice::from_raw_parts(address as *const u8, size as usize).to_vec();
            self.device.unmap_memory(buffer.memory);
            if matches!(format, vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB) {
                for pixel in rgba.chunks_exact_mut(4) { pixel.swap(0, 2); }
            }
            Ok(crate::native_offscreen::OffscreenFrame { width, height, rgba })
        }
    }

    pub(crate) fn release(&mut self) {
        if self.released { return; }
        self.released = true;
        unsafe {
            // This owner runs on the render worker, never an interactive UI.
            let _ = self.device.device_wait_idle();
            if let Some(buffer) = self.buffer.take() {
                self.device.destroy_buffer(buffer.buffer, None);
                self.device.free_memory(buffer.memory, None);
            }
            if self.fence != vk::Fence::null() { self.device.destroy_fence(self.fence, None); self.fence = vk::Fence::null(); }
            if self.pool != vk::CommandPool::null() { self.device.destroy_command_pool(self.pool, None); self.pool = vk::CommandPool::null(); }
        }
    }
}

impl Drop for NativeOffscreenReadback {
    fn drop(&mut self) { self.release(); }
}
