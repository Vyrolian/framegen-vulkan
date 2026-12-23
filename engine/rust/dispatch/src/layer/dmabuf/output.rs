// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! A ring of exported images that replaces one swapchain's lower images.
use super::{
    drm::Object,
    wayland::{Commit, Import, Plane, Settled},
    Result, Transport, FAILED,
};
use crate::private::Private;
use ash::vk::{self, Result as Status};
use std::{
    io::Write,
    os::fd::{FromRawFd, OwnedFd},
    ptr, slice,
    sync::{atomic::Ordering::SeqCst, Arc, Mutex, PoisonError},
    time::Duration,
};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_protocols::wp::linux_drm_syncobj::v1::client::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1 as Proxy;

const MEMORY: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
const SYNC: vk::ExternalSemaphoreHandleTypeFlags = vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD;

pub(in crate::layer) struct Setup<'a> {
    pub device: &'a ash::Device,
    pub get_proc: vk::PFN_vkGetDeviceProcAddr,
    pub memory: &'a vk::PhysicalDeviceMemoryProperties,
    pub format: vk::Format,
    pub extent: vk::Extent2D,
    pub count: usize,
    /// The driver chooses one of these layouts.
    pub modifiers: &'a [u64],
}

/// A timeline in the kernel and at the compositor.
struct Shared {
    object: Object,
    proxy: Proxy,
}

impl Shared {
    fn new(transport: &Transport) -> Result<Self> {
        let object = Object::new(&transport.node).ok_or(FAILED)?;
        let file = object.export().ok_or(FAILED)?;
        let proxy = transport.wire.timeline(&file);
        Ok(Self { object, proxy })
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

#[derive(Default)]
struct Slot {
    image: vk::Image,
    memory: vk::DeviceMemory,
    exported: vk::Semaphore,
    buffer: Option<WlBuffer>,
    release: Option<Shared>,
}

/// The newest use of an image and whether the worker holds it.
#[derive(Clone, Copy, Default)]
struct Use {
    point: u64,
    acquired: bool,
}

struct State {
    import: Import,
    uses: Vec<Use>,
    head: usize,
    point: u64,
    reused: u64,
    unavailable: u64,
    committing: bool,
}

pub(in crate::layer) struct Output {
    transport: Arc<Transport>,
    device: ash::Device,
    memory_fd: ash::khr::external_memory_fd::DeviceFn,
    semaphore_fd: ash::khr::external_semaphore_fd::DeviceFn,
    layout: ash::ext::image_drm_format_modifier::DeviceFn,
    slots: Vec<Slot>,
    /// One copy queue signals every use in order, at the compositor through
    /// `ready` and for the next Vulkan writer through `completed`.
    ready: Option<Shared>,
    binary: Option<Object>,
    completed: vk::Semaphore,
    settled: Arc<Settled>,
    modifier: u64,
    state: Mutex<State>,
}

/// One finished copy, with the operands of its vkQueuePresentKHR.
pub(in crate::layer) struct Frame {
    pub index: u32,
    pub copied: vk::Semaphore,
    pub fence: vk::Fence,
    pub id: Option<u64>,
    pub tearing: bool,
}

impl Output {
    /// # Safety
    /// The device enabled the extensions in queues::DMA and timeline
    /// semaphores, and outlives the result.
    pub unsafe fn create(transport: &Arc<Transport>, setup: &Setup<'_>) -> Result<Arc<Self>> {
        let device = setup.device;
        let load = |name: &std::ffi::CStr| {
            // SAFETY: a live device and a terminated name.
            unsafe { (setup.get_proc)(device.handle(), name.as_ptr()) }
                .map_or(ptr::null(), |f| f as *const _)
        };
        let mut output = Self {
            transport: transport.clone(),
            device: device.clone(),
            memory_fd: ash::khr::external_memory_fd::DeviceFn::load(load),
            semaphore_fd: ash::khr::external_semaphore_fd::DeviceFn::load(load),
            layout: ash::ext::image_drm_format_modifier::DeviceFn::load(load),
            slots: Vec::new(),
            ready: None,
            binary: None,
            completed: vk::Semaphore::null(),
            settled: Arc::default(),
            modifier: 0,
            state: Mutex::new(State {
                import: transport.wire.import(),
                uses: vec![Use::default(); setup.count],
                head: 0,
                point: 0,
                reused: 0,
                unavailable: 0,
                committing: false,
            }),
        };
        // SAFETY: dropping a partial output destroys what it already owns.
        unsafe { output.allocate(setup) }?;
        if !transport.wire.alive() {
            return Err(Status::ERROR_SURFACE_LOST_KHR);
        }
        transport.wire.activate();
        output.state().committing = true;
        transport.committing.fetch_add(1, SeqCst);
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: DMA-BUF output images={} width={} height={} modifier={:#018x}",
            setup.count,
            setup.extent.width,
            setup.extent.height,
            output.modifier
        );
        Ok(Arc::new(output))
    }

    unsafe fn allocate(&mut self, setup: &Setup<'_>) -> Result<()> {
        let d = setup.device;
        self.ready = Some(Shared::new(&self.transport)?);
        self.binary = Some(Object::new(&self.transport.node).ok_or(FAILED)?);
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let timeline = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        // SAFETY: each handle enters self before the next fallible step.
        unsafe {
            self.completed = d.create_semaphore(&timeline, None)?;
            for _ in 0..setup.count {
                self.slots.push(Slot::default());
                let slot = self.slots.last_mut().unwrap();
                let mut layout = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                    .drm_format_modifiers(setup.modifiers);
                let mut external =
                    vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY);
                let info = vk::ImageCreateInfo::default()
                    .push_next(&mut layout)
                    .push_next(&mut external)
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(setup.format)
                    .extent(setup.extent.into())
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST);
                slot.image = d.create_image(&info, None)?;
                let needs = d.get_image_memory_requirements(slot.image);
                let index = setup
                    .memory
                    .memory_types_as_slice()
                    .iter()
                    .enumerate()
                    .position(|(i, kind)| {
                        needs.memory_type_bits & (1 << i) != 0
                            && kind
                                .property_flags
                                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                    })
                    .ok_or(FAILED)?;
                let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(MEMORY);
                let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(slot.image);
                let info = vk::MemoryAllocateInfo::default()
                    .push_next(&mut export)
                    .push_next(&mut dedicated)
                    .allocation_size(needs.size)
                    .memory_type_index(index as u32);
                slot.memory = d.allocate_memory(&info, None)?;
                d.bind_image_memory(slot.image, slot.memory, 0)?;
                let plane = d.get_image_subresource_layout(
                    slot.image,
                    vk::ImageSubresource::default()
                        .aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
                );
                let get = vk::MemoryGetFdInfoKHR::default()
                    .memory(slot.memory)
                    .handle_type(MEMORY);
                let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
                (self.layout.get_image_drm_format_modifier_properties_ext)(
                    d.handle(),
                    slot.image,
                    &mut chosen,
                )
                .result()?;
                let mut fd = -1;
                (self.memory_fd.get_memory_fd_khr)(d.handle(), &get, &mut fd).result()?;
                let plane = Plane {
                    file: OwnedFd::from_raw_fd(fd),
                    offset: u32::try_from(plane.offset).map_err(|_| FAILED)?,
                    pitch: u32::try_from(plane.row_pitch).map_err(|_| FAILED)?,
                    extent: setup.extent,
                    format: setup.format,
                    modifier: chosen.drm_format_modifier,
                };
                self.modifier = plane.modifier;
                let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
                slot.buffer = Some(state.import.buffer(&self.transport.wire, plane)?);
                slot.release = Some(Shared::new(&self.transport)?);
                let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(SYNC);
                let info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
                slot.exported = d.create_semaphore(&info, None)?;
            }
        }
        Ok(())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn images(&self) -> impl Iterator<Item = vk::Image> + '_ {
        self.slots.iter().map(|slot| slot.image)
    }

    pub fn transport(&self) -> &Arc<Transport> {
        &self.transport
    }

    /// As vkAcquireNextImageKHR without a timeout. The semaphore receives an
    /// already signaled payload.
    ///
    /// # Safety
    /// The semaphore is unsignaled and has no pending operation.
    pub unsafe fn acquire(&self, semaphore: vk::Semaphore, index: &mut u32) -> Status {
        let mut state = self.state();
        if !state.committing || !self.transport.wire.alive() {
            return Status::ERROR_SURFACE_LOST_KHR;
        }
        let count = self.slots.len();
        for i in (0..count).map(|i| (state.head + i) % count) {
            let Use { point, acquired } = state.uses[i];
            if acquired {
                continue;
            }
            if point != 0 {
                match self.idle(i, point) {
                    Ok(true) => state.reused += 1,
                    Ok(false) => continue,
                    Err(error) => return error,
                }
            }
            let info = vk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(semaphore)
                .flags(vk::SemaphoreImportFlags::TEMPORARY)
                .handle_type(SYNC)
                .fd(-1);
            // SAFETY: the special value -1 imports a signaled payload.
            let imported =
                unsafe { (self.semaphore_fd.import_semaphore_fd_khr)(self.device.handle(), &info) };
            if imported != Status::SUCCESS {
                return imported;
            }
            state.uses[i].acquired = true;
            state.head = (i + 1) % count;
            *index = i as u32;
            return Status::SUCCESS;
        }
        state.unavailable += 1;
        Status::NOT_READY
    }

    /// The compositor can release a replaced image before its copy finishes,
    /// so check the writer too. Vulkan sees the writer only through its own
    /// semaphore, which orders the next layout transition on another queue.
    fn idle(&self, index: usize, point: u64) -> Result<bool> {
        let (Some(ready), Some(release)) = (&self.ready, &self.slots[index].release) else {
            return Err(FAILED);
        };
        if !ready
            .object
            .both_reached(&release.object, point)
            .map_err(|()| Status::ERROR_SURFACE_LOST_KHR)?
        {
            return Ok(false);
        }
        // SAFETY: a live timeline of this device.
        let value = unsafe { self.device.get_semaphore_counter_value(self.completed) }?;
        Ok(value >= point)
    }

    /// Submit the image's completion and commit it. Allocation errors leave
    /// the semaphore and fence unused, as for vkQueuePresentKHR.
    ///
    /// # Safety
    /// The image is acquired, and `copied` is signaled by a submission on the
    /// private compute queue. The fence is unsignaled and unused.
    pub unsafe fn present(&self, queue: &Private, frame: &Frame) -> Status {
        let index = frame.index as usize;
        let mut state = self.state();
        if !state.committing || !state.uses.get(index).is_some_and(|u| u.acquired) {
            return FAILED;
        }
        let slot = &self.slots[index];
        let (Some(ready), Some(release), Some(buffer), Some(binary)) =
            (&self.ready, &slot.release, &slot.buffer, &self.binary)
        else {
            return FAILED;
        };
        let point = state.point + 1;
        let signals = [slot.exported, self.completed];
        let values = [0, point];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&[0])
            .signal_semaphore_values(&values);
        let info = vk::SubmitInfo::default()
            .push_next(&mut timeline)
            .wait_semaphores(slice::from_ref(&frame.copied))
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
            .signal_semaphores(&signals);
        // SAFETY: the same private queue as both copies, under its lock.
        let submitted =
            unsafe { queue.untailed(true, self.device.fp_v1_0().queue_submit, &info, frame.fence) };
        if submitted != Status::SUCCESS {
            return submitted;
        }
        state.point = point;
        state.uses[index].point = point;
        // The submission consumed the operands. Nothing may repeat it, so
        // every failure from here ends this output.
        let get = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(slot.exported)
            .handle_type(SYNC);
        let mut fd = -1;
        // SAFETY: the signal operation above is pending or complete.
        let exported = unsafe {
            (self.semaphore_fd.get_semaphore_fd_khr)(self.device.handle(), &get, &mut fd)
        };
        if exported == Status::ERROR_DEVICE_LOST {
            return exported;
        }
        let attached = exported == Status::SUCCESS
            && if fd < 0 {
                // Already signaled.
                ready.object.signal(point)
            } else {
                // SAFETY: a successful export returned a new descriptor.
                let file = unsafe { OwnedFd::from_raw_fd(fd) };
                binary.import(&file) && ready.object.append(point, binary)
            };
        state.import.discard();
        let committed = attached
            && self.transport.wire.commit(Commit {
                buffer,
                ready: &ready.proxy,
                release: &release.proxy,
                point,
                tearing: frame.tearing,
                feedback: frame.id.map(|id| (self.settled.clone(), id)),
            });
        if !committed {
            self.end(&mut state);
            return Status::ERROR_SURFACE_LOST_KHR;
        }
        state.uses[index].acquired = false;
        Status::SUCCESS
    }

    /// Return an image that no copy or present will use.
    pub fn release(&self, index: u32) {
        if let Some(used) = self.state().uses.get_mut(index as usize) {
            used.acquired = false;
        }
    }

    pub fn wait(&self, id: u64, timeout: Duration) -> Status {
        self.settled
            .wait(id, timeout, || self.transport.wire.alive())
    }

    fn end(&self, state: &mut State) {
        if std::mem::take(&mut state.committing) {
            self.transport.committing.fetch_sub(1, SeqCst);
        }
    }

    /// Commit nothing more. A replacement may then use either transport.
    pub fn stop(&self) {
        self.end(&mut self.state());
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.stop();
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if state.point != 0 {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: DMA-BUF commits={} reused={} unavailable={}",
                state.point,
                state.reused,
                state.unavailable
            );
        }
        let d = &self.device;
        // SAFETY: the compositor holds its own references to the memory and
        // timelines. Vulkan's last use ends at the newest submitted point.
        unsafe {
            if state.point != 0 {
                let wait = vk::SemaphoreWaitInfo::default()
                    .semaphores(slice::from_ref(&self.completed))
                    .values(slice::from_ref(&state.point));
                let _ = d.wait_semaphores(&wait, u64::MAX);
            }
            for slot in self.slots.drain(..) {
                if let Some(buffer) = slot.buffer {
                    buffer.destroy();
                }
                d.destroy_semaphore(slot.exported, None);
                d.destroy_image(slot.image, None);
                d.free_memory(slot.memory, None);
            }
            d.destroy_semaphore(self.completed, None);
        }
    }
}
