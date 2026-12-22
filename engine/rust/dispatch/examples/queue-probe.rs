// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Headless queue checks. Submission is opt-in.
#[path = "queue-probe/layer.rs"]
mod layer;
#[path = "queue-probe/reuse.rs"]
mod reuse;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Inspect,
    Tail,
    Reuse,
    Layer,
}
use ash::{vk, Entry};
use fgvk_dispatch::{
    loader,
    physical::{Commands, Physical},
    private::{Private, Tag, Timeline},
    queues::{Plan, Queue, Settings},
};
use std::process::ExitCode;

unsafe fn check_tail(
    device: &ash::Device,
    application: vk::Queue,
    present: vk::Queue,
    compute: Option<vk::Queue>,
) -> vk::Result {
    let lower = device.fp_v1_0();
    // SAFETY: the device was created with timeline support, and the probe
    // owns every queue. Neither submit contains a command buffer.
    unsafe {
        let owner = Private::create(
            device.handle(),
            present,
            compute,
            Some(Timeline {
                create: lower.create_semaphore,
                destroy: lower.destroy_semaphore,
            }),
            false,
        );
        let Some((tail, _)) = owner.submitted() else {
            owner.retire();
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let mut status = vk::Result::SUCCESS;
        for _ in 0..2 {
            status = owner.submit(
                lower.queue_submit,
                &vk::SubmitInfo::default(),
                vk::Fence::null(),
                Tag::default(),
            );
            if status != vk::Result::SUCCESS {
                break;
            }
        }
        let idle = owner.queue_idle(application, lower.queue_wait_idle);
        if idle != vk::Result::SUCCESS {
            let fallback = owner.device_idle(lower.device_wait_idle);
            if !matches!(
                fallback,
                vk::Result::SUCCESS | vk::Result::ERROR_DEVICE_LOST
            ) {
                // Avoid destroying resources with unknown completion.
                eprintln!("framegen-vulkan: queue probe cannot establish completion, exiting");
                std::process::exit(1);
            }
            status = idle;
        }
        if status == vk::Result::SUCCESS {
            let submitted = owner.submitted().unwrap().1;
            match device.get_semaphore_counter_value(tail) {
                Ok(completed) if completed == 2 && submitted == completed => {
                    println!(
                        "framegen-vulkan: queue probe submitted={submitted} completed={completed}"
                    );
                }
                Ok(_) => status = vk::Result::ERROR_UNKNOWN,
                Err(error) => status = error,
            }
        }
        owner.retire();
        status
    }
}

unsafe fn probe(
    instance: &ash::Instance,
    physical: &Physical,
    mode: Mode,
) -> Result<(), vk::Result> {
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
    if mode != Mode::Inspect {
        if plan.graphics.or(plan.worker).is_none() {
            return Err(vk::Result::ERROR_FEATURE_NOT_PRESENT);
        }
        // SAFETY: the selected physical device was enumerated by this instance.
        unsafe {
            if instance
                .get_physical_device_properties(physical.handle)
                .api_version
                < vk::API_VERSION_1_2
            {
                return Err(vk::Result::ERROR_INCOMPATIBLE_DRIVER);
            }
            let mut supported = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
            let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut supported);
            instance.get_physical_device_features2(physical.handle, &mut features);
            if supported.timeline_semaphore != vk::TRUE {
                return Err(vk::Result::ERROR_FEATURE_NOT_PRESENT);
            }
        }
    }
    // SAFETY: all requests use the unmodified device counts. Handles are
    // inspected only during this callback, before device destruction.
    let result = unsafe {
        plan.with_requests(&application, |requests| {
            let mut feature =
                vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
            let mut info = vk::DeviceCreateInfo::default().queue_create_infos(requests);
            if mode != Mode::Inspect {
                info = info.push_next(&mut feature);
            }
            let device = match instance.create_device(physical.handle, &info, None) {
                Ok(device) => device,
                Err(error) => return error,
            };
            let mut handles = Vec::new();
            let mut status = vk::Result::SUCCESS;
            let caller = Queue { family, index: 0 };
            for location in [Some(caller), plan.graphics, plan.worker]
                .into_iter()
                .flatten()
            {
                let handle = device.get_device_queue(location.family, location.index);
                if handle == vk::Queue::null() || handles.contains(&handle) {
                    status = vk::Result::ERROR_INITIALIZATION_FAILED;
                    break;
                }
                handles.push(handle);
            }
            if status == vk::Result::SUCCESS && mode != Mode::Inspect {
                let compute = plan.worker.map(|_| *handles.last().unwrap());
                status = if mode == Mode::Reuse {
                    match (plan.graphics, plan.worker, compute) {
                        (Some(graphics), Some(worker), Some(compute)) => {
                            let memory =
                                instance.get_physical_device_memory_properties(physical.handle);
                            reuse::run(
                                &device,
                                memory,
                                graphics.family,
                                worker.family,
                                handles[0],
                                handles[1],
                                compute,
                            )
                        }
                        _ => vk::Result::ERROR_FEATURE_NOT_PRESENT,
                    }
                } else {
                    check_tail(&device, handles[0], handles[1], compute)
                };
            }
            device.destroy_device(None);
            println!(
                concat!(
                    "framegen-vulkan: queue probe vendor={:#x} families={} extensions={} ",
                    "graphics={:?} worker={:?} distinct={}"
                ),
                physical.vendor,
                physical.families.len(),
                physical.extensions.len(),
                plan.graphics,
                plan.worker,
                handles.len()
            );
            status
        })
    };
    result.result()
}

fn run(mode: Mode) -> Result<(), vk::Result> {
    let entry = Entry::linked();
    if mode == Mode::Layer {
        return layer::run(&entry);
    }
    let app = vk::ApplicationInfo::default()
        .application_name(c"fgvk-queue-probe")
        .api_version(if mode != Mode::Inspect {
            vk::API_VERSION_1_2
        } else {
            vk::API_VERSION_1_1
        });
    let info = vk::InstanceCreateInfo::default().application_info(&app);
    // SAFETY: this probe owns the instance through all queries. The same
    // system loader supplies dispatch for that instance and its children.
    unsafe {
        let instance = entry.create_instance(&info, None)?;
        let result = (|| {
            let commands = Commands::load(
                &loader::Instance {
                    handle: instance.handle(),
                    get_proc: entry.static_fn().get_instance_proc_addr,
                },
                app.api_version,
            )?;
            let physical = instance
                .enumerate_physical_devices()?
                .into_iter()
                .next()
                .ok_or(vk::Result::ERROR_INITIALIZATION_FAILED)?;
            let device = commands.inspect(physical)?;
            probe(&instance, &device, mode)
        })();
        instance.destroy_instance(None);
        result
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mode = match (args.next().as_deref(), args.next()) {
        (None, None) => Mode::Inspect,
        (Some("--tail"), None) => Mode::Tail,
        (Some("--reuse"), None) => Mode::Reuse,
        (Some("--layer"), None) => Mode::Layer,
        _ => {
            eprintln!("framegen-vulkan: usage queue-probe [--tail|--reuse|--layer]");
            return ExitCode::FAILURE;
        }
    };
    match run(mode) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("framegen-vulkan: queue probe failed with {error:?}");
            ExitCode::FAILURE
        }
    }
}
