// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Opt-in headless check. No swapchain, submissions, or renderer installation.
use ash::{vk, Entry};
use fgvk_dispatch::{
    loader,
    physical::{Commands, Physical},
    queues::{Plan, Queue, Settings},
};
use std::process::ExitCode;

unsafe fn probe(instance: &ash::Instance, physical: &Physical) -> Result<(), vk::Result> {
    let family = physical
        .families
        .iter()
        .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS) && f.queue_count > 0)
        .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)? as u32;
    let application = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(family)
        .queue_priorities(&[1.0])];
    let plan = Plan::select(
        Settings {
            provisioned: true,
            worker_requested: true,
            compute_present: true,
            ..Settings::default()
        },
        true,
        &application,
        &physical.families,
        physical.vendor,
        &physical.extensions,
    );
    // SAFETY: all requests use the unmodified device counts. Handles are
    // inspected only during this callback. No GPU work is issued.
    let result = unsafe {
        plan.with_requests(&application, |requests| {
        let info = vk::DeviceCreateInfo::default().queue_create_infos(requests);
        let device = match instance.create_device(physical.handle, &info, None) {
            Ok(device) => device,
            Err(error) => return error,
        };
        let mut handles = Vec::new();
        let mut status = vk::Result::SUCCESS;
        for location in [Some(Queue { family, index: 0 }), plan.graphics, plan.worker].into_iter().flatten() {
            let handle = device.get_device_queue(location.family, location.index);
            if handle == vk::Queue::null() || handles.contains(&handle) {
                status = vk::Result::ERROR_INITIALIZATION_FAILED;
                break;
            }
            handles.push(handle);
        }
        device.destroy_device(None);
        println!("framegen-vulkan: queue probe vendor={:#x} families={} extensions={} graphics={:?} worker={:?} distinct={}",
            physical.vendor, physical.families.len(), physical.extensions.len(), plan.graphics, plan.worker, handles.len());
        status
    })
    };
    result.result()
}

fn run() -> Result<(), vk::Result> {
    let entry = Entry::linked();
    let app = vk::ApplicationInfo::default()
        .application_name(c"fgvk-queue-probe")
        .api_version(vk::API_VERSION_1_1);
    let info = vk::InstanceCreateInfo::default().application_info(&app);
    // SAFETY: this probe owns the instance through all queries. The same
    // system loader supplies dispatch for that instance and its children.
    unsafe {
        let instance = entry.create_instance(&info, None)?;
        let result = (|| {
            let commands = Commands::load(&loader::Instance {
                handle: instance.handle(),
                get_proc: entry.static_fn().get_instance_proc_addr,
            })?;
            let physical = instance
                .enumerate_physical_devices()?
                .into_iter()
                .next()
                .ok_or(vk::Result::ERROR_INITIALIZATION_FAILED)?;
            let device = commands.inspect(physical)?;
            probe(&instance, &device)
        })();
        instance.destroy_instance(None);
        result
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("framegen-vulkan: queue probe failed with {error:?}");
            ExitCode::FAILURE
        }
    }
}
