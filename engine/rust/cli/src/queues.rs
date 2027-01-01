// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Headless hardware preview. The UI never links to Vulkan. Only a game
//! can tell which queues are free and whether its surface can use them.
use ash::{vk, Entry};
use fgvk_dispatch::{
    loader,
    physical::{Commands, Physical},
    queues::{Reservation, Wish},
};
use fgvk_policy::profile::CopyMode;

fn preview(card: &Physical) -> Option<String> {
    let graphics = card
        .families
        .iter()
        .position(|f| f.queue_count != 0 && f.queue_flags.contains(vk::QueueFlags::GRAPHICS))?;
    let request = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(graphics as u32)
        .queue_priorities(&[1.0])];
    let plan = |mode| {
        Reservation::new(
            card,
            Wish {
                copies: Some(mode),
                dma_buf: true,
                ..Wish::default()
            },
        )
        .probe(&request)
    };
    let auto = plan(CopyMode::Auto);
    let nvidia = card.vendor == 0x10de && card.driver == vk::DriverId::NVIDIA_PROPRIETARY;
    let compute = auto.worker.is_some();
    let encode = nvidia && auto.copy.is_some();
    let transfer = plan(CopyMode::Transfer).copy.is_some();
    let name = card.name.as_ref()?.replace(['\r', '\n', '\t'], " ");
    Some(format!(
        "queues-v1 {} {} {} {} {} {name}",
        u8::from(nvidia),
        u8::from(compute),
        u8::from(encode),
        u8::from(transfer),
        u8::from(auto.dma_buf)
    ))
}

pub(super) fn report() -> Result<(), String> {
    // SAFETY: the system Vulkan loader lives until the instance is destroyed.
    let entry = unsafe { Entry::load() }.map_err(|e| e.to_string())?;
    let app = vk::ApplicationInfo::default()
        .application_name(c"fgvk-queue-options")
        .api_version(vk::API_VERSION_1_2);
    let info = vk::InstanceCreateInfo::default().application_info(&app);
    // SAFETY: this process owns the instance and only reads the enumerated
    // devices through its own dispatch table. No logical device is created.
    unsafe {
        let instance = entry
            .create_instance(&info, None)
            .map_err(|e| e.to_string())?;
        let result = (|| -> Result<(), vk::Result> {
            let commands = Commands::load(
                &loader::Instance {
                    callbacks: None,
                    handle: instance.handle(),
                    get_proc: entry.static_fn().get_instance_proc_addr,
                },
                app.api_version,
            )?;
            for device in instance.enumerate_physical_devices()? {
                if let Some(line) = commands
                    .inspect(device)
                    .ok()
                    .and_then(|card| preview(&card))
                {
                    println!("{line}");
                }
            }
            Ok(())
        })();
        instance.destroy_instance(None);
        result.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vk::QueueFlags as Q;
    #[test]
    fn encode_needs_a_real_copy_family_and_compute_worker() {
        let family = |flags| vk::QueueFamilyProperties {
            queue_flags: flags,
            queue_count: 2,
            ..Default::default()
        };
        let mut card = Physical {
            name: Some("Test GPU".into()),
            vendor: 0x10de,
            device: 0x28e0,
            driver: vk::DriverId::NVIDIA_PROPRIETARY,
            api_version: vk::API_VERSION_1_2,
            families: vec![
                family(Q::GRAPHICS | Q::COMPUTE),
                family(Q::COMPUTE),
                family(Q::TRANSFER | Q::VIDEO_ENCODE_KHR),
            ],
            ..Default::default()
        };
        assert_eq!(preview(&card).unwrap(), "queues-v1 1 1 1 0 0 Test GPU");
        card.families[2] = family(Q::TRANSFER);
        assert_eq!(preview(&card).unwrap(), "queues-v1 1 1 0 1 0 Test GPU");
        card.device = 0x13c0;
        assert_eq!(preview(&card).unwrap(), "queues-v1 1 0 0 0 0 Test GPU");
    }
}
