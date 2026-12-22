// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Ordinary application-side calls. Only the explicit layer adds queues.
use ash::{vk, Device, Entry, Instance};
type Result<T> = std::result::Result<T, vk::Result>;

struct Parent(Instance);

impl Parent {
    fn new(entry: &Entry) -> Result<Self> {
        let app = vk::ApplicationInfo::default()
            .application_name(c"fgvk-queue-probe")
            .api_version(vk::API_VERSION_1_2);
        let names = [ash::khr::surface::NAME.as_ptr()];
        let info = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_extension_names(&names);
        // SAFETY: the linked entry outlives all instances.
        unsafe { entry.create_instance(&info, None).map(Self) }
    }

    fn device(&self) -> Result<Child<'_>> {
        // SAFETY: queries and creation use this instance's own physical device.
        unsafe {
            let physical = self
                .0
                .enumerate_physical_devices()?
                .into_iter()
                .next()
                .ok_or(vk::Result::ERROR_INITIALIZATION_FAILED)?;
            let family = self
                .0
                .get_physical_device_queue_family_properties(physical)
                .iter()
                .position(|f| f.queue_count > 0 && f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)? as u32;
            let requests = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])];
            let names = [ash::khr::swapchain::NAME.as_ptr()];
            let info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&requests)
                .enabled_extension_names(&names);
            let device = self.0.create_device(physical, &info, None)?;
            Ok(Child {
                device,
                family,
                _parent: self,
            })
        }
    }
}

impl Drop for Parent {
    fn drop(&mut self) {
        // SAFETY: all borrowing children have been destroyed.
        unsafe { self.0.destroy_instance(None) };
    }
}

struct Child<'a> {
    device: Device,
    family: u32,
    _parent: &'a Parent,
}

impl Child<'_> {
    fn check(&self) -> Result<()> {
        // SAFETY: the only application queue was requested explicitly.
        unsafe {
            let queue = self.device.get_device_queue(self.family, 0);
            if queue == vk::Queue::null() {
                return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
            }
            self.device.queue_wait_idle(queue)
        }
    }
}

impl Drop for Child<'_> {
    fn drop(&mut self) {
        // SAFETY: this diagnostic mode never submits work.
        unsafe { self.device.destroy_device(None) };
    }
}

pub(super) fn run(entry: &Entry) -> Result<()> {
    let first = Parent::new(entry)?;
    let a = first.device()?;
    let second = Parent::new(entry)?;
    let b = second.device()?;
    a.check()?;
    drop(a);
    drop(first);
    b.check()?;
    let c = second.device()?;
    b.check()?;
    drop(b);
    c.check()?;
    println!("framegen-vulkan: client instances=2 devices=3 queue_checks=4");
    Ok(())
}
