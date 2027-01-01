// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Runs the ways to the screen on a device that finishes everything at once.
//! It checks what the layer owes the driver: every binary signal has one wait,
//! no fence is signaled twice, and every image is presented or given back.
use super::{
    first::{First, Screens, Writer},
    output::Reply,
    storage::{Destination, Transition},
    support, *,
};
use crate::{feed::Feed, layout::Layouts, private::Timeline, transport::Commands};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    ffi::{c_char, c_void, CStr},
    mem, ptr,
};

const LOST: Status = Status::ERROR_DEVICE_LOST;
const MEMORY: Status = Status::ERROR_OUT_OF_DEVICE_MEMORY;
const EXTENT: vk::Extent2D = vk::Extent2D {
    width: 64,
    height: 32,
};

#[derive(Default)]
struct Driver {
    handles: u64,
    /// Semaphores with a signal that nothing has waited on, and the image
    /// whose acquisition sent it.
    signaled: HashMap<vk::Semaphore, Option<u32>>,
    /// The value of each timeline.
    timelines: HashMap<vk::Semaphore, u64>,
    /// Delay one signal until a submission or host wait explicitly orders it.
    delayed: Option<(vk::Semaphore, u64)>,
    /// Signaled fences, with the image as above.
    fences: HashMap<vk::Fence, Option<u32>>,
    /// Lower images that the layer may acquire, the longest unused one first.
    free: VecDeque<u32>,
    /// Those that it has, and whether something has waited for them.
    taken: HashMap<u32, bool>,
    /// Submissions and presents so far, and which of them fail.
    calls: usize,
    fail: Option<(std::ops::Range<usize>, Status)>,
    lost: bool,
    presented: Vec<u32>,
    faults: Vec<String>,
}

impl Driver {
    fn check(&mut self, fine: bool, fault: impl FnOnce() -> String) {
        if !fine {
            self.faults.push(fault());
        }
    }

    /// The next submission or present. An error leaves everything as it was.
    fn call(&mut self, present: bool) -> Status {
        self.calls += 1;
        let status = match &self.fail {
            Some((at, status)) if at.contains(&self.calls) => *status,
            _ => Status::SUCCESS,
        };
        let status = match status {
            Status::ERROR_OUT_OF_DATE_KHR if !present => Status::SUCCESS,
            other => other,
        };
        self.lost |= status == LOST;
        if self.lost {
            LOST
        } else {
            status
        }
    }

    fn wait(&mut self, semaphore: vk::Semaphore, value: u64) {
        if self.delayed == Some((semaphore, value)) {
            self.delayed = None;
            self.signal(semaphore, value);
        }
        match self.timelines.get(&semaphore).copied() {
            Some(reached) => self.check(reached >= value, || {
                format!("{semaphore:?} is waited for at {value}, before {reached}")
            }),
            None => {
                let signal = self.signaled.remove(&semaphore);
                self.check(signal.is_some(), || format!("{semaphore:?} has no signal"));
                if let Some(index) = signal.flatten() {
                    self.taken.insert(index, true);
                }
            }
        }
    }

    fn signal(&mut self, semaphore: vk::Semaphore, value: u64) {
        match self.timelines.get_mut(&semaphore) {
            Some(reached) => {
                let last = mem::replace(reached, value);
                self.check(last < value, || {
                    format!("{semaphore:?} from {last} to {value}")
                });
            }
            None => {
                let old = self.signaled.insert(semaphore, None);
                self.check(old.is_none(), || format!("{semaphore:?} is signaled twice"));
            }
        }
    }

    fn fence(&mut self, fence: vk::Fence, image: Option<u32>) {
        if fence != vk::Fence::null() {
            let old = self.fences.insert(fence, image);
            self.check(old.is_none(), || format!("{fence:?} is signaled twice"));
        }
    }

    fn fence_status(&mut self, fence: vk::Fence) -> Status {
        if self.lost {
            return LOST;
        }
        let Some(&image) = self.fences.get(&fence) else {
            return Status::NOT_READY;
        };
        // The fence of an acquisition proves it as well as its semaphore.
        if let Some(waited) = image.and_then(|i| self.taken.get_mut(&i)) {
            *waited = true;
        }
        Status::SUCCESS
    }

    /// The image leaves the layer, by a present or a release.
    fn give_back(&mut self, index: u32) {
        let waited = self.taken.remove(&index);
        self.check(waited == Some(true), || {
            format!("image {index} leaves without its acquisition: {waited:?}")
        });
        self.free.push_back(index);
    }
}

thread_local! { static DRIVER: RefCell<Driver> = RefCell::default(); }

fn driver<R>(call: impl FnOnce(&mut Driver) -> R) -> R {
    DRIVER.with_borrow_mut(call)
}

unsafe fn array<'a, T>(first: *const T, count: u32) -> &'a [T] {
    if count == 0 {
        return &[];
    }
    // SAFETY: every caller passes a Vulkan array with its own count.
    unsafe { slice::from_raw_parts(first, count as usize) }
}

fn next_handle() -> u64 {
    driver(|d| {
        d.handles += 1;
        d.handles
    })
}

/// Non-dispatchable handles are 64 bits on both targets.
unsafe extern "system" fn create(
    _: vk::Device,
    _: *const c_void,
    _: *const c_void,
    out: *mut u64,
) -> Status {
    // SAFETY: all these commands have this shape and one output handle.
    unsafe { out.write(next_handle()) };
    Status::SUCCESS
}

unsafe extern "system" fn create_semaphore(
    device: vk::Device,
    info: *const vk::SemaphoreCreateInfo<'_>,
    alloc: *const c_void,
    out: *mut u64,
) -> Status {
    // SAFETY: as above. Only a timeline has a second structure here.
    unsafe {
        let status = create(device, info.cast(), alloc, out);
        if !(*info).p_next.is_null() {
            driver(|d| d.timelines.insert(vk::Semaphore::from_raw(*out), 0));
        }
        status
    }
}

unsafe extern "system" fn allocate(
    _: vk::Device,
    info: *const vk::CommandBufferAllocateInfo<'_>,
    out: *mut vk::CommandBuffer,
) -> Status {
    // SAFETY: the caller supplies the requested number of pointer-sized handles.
    unsafe {
        for i in 0..(*info).command_buffer_count as usize {
            out.add(i).write(vk::CommandBuffer::from_raw(next_handle()));
        }
    }
    Status::SUCCESS
}

const _: vk::PFN_vkAllocateCommandBuffers = allocate;

unsafe extern "system" fn begin(
    _: vk::CommandBuffer,
    _: *const vk::CommandBufferBeginInfo<'_>,
) -> Status {
    Status::SUCCESS
}

unsafe extern "system" fn end(_: vk::CommandBuffer) -> Status {
    Status::SUCCESS
}

unsafe extern "system" fn barrier(
    _: vk::CommandBuffer,
    _: vk::PipelineStageFlags,
    _: vk::PipelineStageFlags,
    _: vk::DependencyFlags,
    _: u32,
    _: *const vk::MemoryBarrier<'_>,
    _: u32,
    _: *const vk::BufferMemoryBarrier<'_>,
    _: u32,
    _: *const vk::ImageMemoryBarrier<'_>,
) {
}

unsafe extern "system" fn copy_image(
    _: vk::CommandBuffer,
    _: vk::Image,
    _: vk::ImageLayout,
    _: vk::Image,
    _: vk::ImageLayout,
    _: u32,
    _: *const vk::ImageCopy,
) {
}

unsafe extern "system" fn reset_pool(
    _: vk::Device,
    _: vk::CommandPool,
    _: vk::CommandPoolResetFlags,
) -> Status {
    Status::SUCCESS
}

unsafe extern "system" fn destroy(
    _: vk::Device,
    _: vk::Semaphore,
    _: *const vk::AllocationCallbacks<'_>,
) {
}

unsafe extern "system" fn set_data(_: vk::Device, _: *mut c_void) -> Status {
    Status::SUCCESS
}

unsafe extern "system" fn queue_submit(
    _: vk::Queue,
    count: u32,
    infos: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> Status {
    let status = driver(|d| d.call(false));
    if status != Status::SUCCESS {
        return status;
    }
    // SAFETY: the arrays live through the call, and only timeline values are
    // chained to a submission here.
    unsafe {
        for info in array(infos, count) {
            let times = info.p_next.cast::<vk::TimelineSemaphoreSubmitInfo<'_>>();
            let (waits, signals) = times.as_ref().map_or((&[][..], &[][..]), |t| {
                (
                    array(t.p_wait_semaphore_values, t.wait_semaphore_value_count),
                    array(t.p_signal_semaphore_values, t.signal_semaphore_value_count),
                )
            });
            let value = |values: &[u64], i: usize| values.get(i).copied().unwrap_or(0);
            let wait = array(info.p_wait_semaphores, info.wait_semaphore_count);
            for (i, &semaphore) in wait.iter().enumerate() {
                driver(|d| d.wait(semaphore, value(waits, i)));
            }
            let signal = array(info.p_signal_semaphores, info.signal_semaphore_count);
            for (i, &semaphore) in signal.iter().enumerate() {
                driver(|d| d.signal(semaphore, value(signals, i)));
            }
        }
    }
    driver(|d| d.fence(fence, None));
    Status::SUCCESS
}

unsafe extern "system" fn queue_present(
    _: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> Status {
    let status = driver(|d| d.call(true));
    // The presentation engine takes what it refuses for the surface's sake.
    let taken = matches!(status, Status::SUCCESS | Status::ERROR_OUT_OF_DATE_KHR);
    if taken {
        // SAFETY: the layer presents one image behind one semaphore, and
        // always chains the fence of that present first.
        unsafe {
            let fences = (*info)
                .p_next
                .cast::<vk::SwapchainPresentFenceInfoEXT<'_>>();
            let (fence, index) = (*(*fences).p_fences, *(*info).p_image_indices);
            let copied = *(*info).p_wait_semaphores;
            driver(|d| {
                d.wait(copied, 0);
                d.fence(fence, None);
                d.give_back(index);
                d.presented.push(index);
            });
        }
    }
    status
}

unsafe extern "system" fn acquire(
    _: vk::Device,
    _: vk::SwapchainKHR,
    _: u64,
    semaphore: vk::Semaphore,
    fence: vk::Fence,
    out: *mut u32,
) -> Status {
    driver(|d| {
        if d.lost {
            return LOST;
        }
        let Some(index) = d.free.pop_front() else {
            return Status::NOT_READY;
        };
        d.signal(semaphore, 0);
        d.signaled.insert(semaphore, Some(index));
        d.fence(fence, Some(index));
        d.taken.insert(index, false);
        // SAFETY: the layer supplies the index to write.
        unsafe { out.write(index) };
        Status::SUCCESS
    })
}

unsafe extern "system" fn release(
    _: vk::Device,
    info: *const vk::ReleaseSwapchainImagesInfoEXT<'_>,
) -> Status {
    // SAFETY: the layer supplies the array with its count.
    for &index in unsafe { array((*info).p_image_indices, (*info).image_index_count) } {
        driver(|d| d.give_back(index));
    }
    Status::SUCCESS
}

unsafe extern "system" fn fence_status(_: vk::Device, fence: vk::Fence) -> Status {
    driver(|d| d.fence_status(fence))
}

unsafe extern "system" fn reset(_: vk::Device, count: u32, fences: *const vk::Fence) -> Status {
    // SAFETY: the layer supplies the array with its count.
    for fence in unsafe { array(fences, count) } {
        driver(|d| d.fences.remove(fence));
    }
    Status::SUCCESS
}

/// Everything submitted has finished, so a fence without a signal is a wait
/// that would never end.
unsafe extern "system" fn wait_fences(
    _: vk::Device,
    count: u32,
    fences: *const vk::Fence,
    _: vk::Bool32,
    _: u64,
) -> Status {
    // SAFETY: the layer supplies the array with its count.
    for &fence in unsafe { array(fences, count) } {
        let status = driver(|d| d.fence_status(fence));
        if status == Status::NOT_READY {
            driver(|d| d.faults.push(format!("a wait for {fence:?} never ends")));
        }
        if status != Status::SUCCESS {
            return status;
        }
    }
    Status::SUCCESS
}

unsafe extern "system" fn wait_timelines(
    _: vk::Device,
    info: *const vk::SemaphoreWaitInfo<'_>,
    _: u64,
) -> Status {
    // SAFETY: the layer supplies both arrays with their count.
    unsafe {
        let count = (*info).semaphore_count;
        let semaphores = array((*info).p_semaphores, count);
        for (&s, &value) in semaphores.iter().zip(array((*info).p_values, count)) {
            driver(|d| d.wait(s, value));
        }
    }
    driver(|d| if d.lost { LOST } else { Status::SUCCESS })
}

unsafe extern "system" fn counter(_: vk::Device, handle: vk::Semaphore, out: *mut u64) -> Status {
    // SAFETY: the layer supplies the value to write.
    unsafe { out.write(driver(|d| d.timelines[&handle])) };
    Status::SUCCESS
}

/// A missing command stops the test with its name.
fn command(name: &CStr) -> *const c_void {
    match name.to_bytes() {
        b"vkCreateSemaphore" => create_semaphore as *const c_void,
        b"vkDestroySemaphore" => destroy as *const c_void,
        b"vkCreateFence" | b"vkCreateCommandPool" => create as *const c_void,
        b"vkAllocateCommandBuffers" => allocate as *const c_void,
        b"vkBeginCommandBuffer" => begin as *const c_void,
        b"vkEndCommandBuffer" => end as *const c_void,
        b"vkCmdPipelineBarrier" => barrier as *const c_void,
        b"vkCmdCopyImage" => copy_image as *const c_void,
        b"vkResetCommandPool" => reset_pool as *const c_void,
        b"vkQueueSubmit" => queue_submit as *const c_void,
        b"vkGetFenceStatus" => fence_status as *const c_void,
        b"vkResetFences" => reset as *const c_void,
        b"vkWaitForFences" => wait_fences as *const c_void,
        b"vkWaitSemaphores" => wait_timelines as *const c_void,
        b"vkGetSemaphoreCounterValue" => counter as *const c_void,
        _ => ptr::null(),
    }
}

/// Nothing here asks the physical device a question.
unsafe extern "system" fn unused() {}

unsafe extern "system" fn instance_proc(
    _: vk::Instance,
    _: *const c_char,
) -> vk::PFN_vkVoidFunction {
    Some(unused)
}

unsafe extern "system" fn device_proc(_: vk::Device, _: *const c_char) -> vk::PFN_vkVoidFunction {
    None
}

/// Who copies the outputs that no booking holds.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Copies {
    Compute,
    /// On a queue of its own, with the transition on the presenting one.
    Separate,
    Graphics,
}

fn factory(copies: Copies) -> Factory {
    let handle = vk::Device::from_raw(1);
    let queue = vk::Queue::from_raw;
    let instance = loader::Instance {
        callbacks: None,
        handle: vk::Instance::null(),
        get_proc: instance_proc,
    };
    // SAFETY: the simulated commands accept every handle.
    unsafe {
        let device = ash::Device::load_with(command, handle);
        let owner =
            Private::create(handle, queue(1), Some(queue(2)), None).with_wsi_copy(Some(queue(3)));
        let compute = factory::Families::new(0, 2, true);
        let (private, families) = match copies {
            Copies::Compute => (owner.compute_output().unwrap(), compute),
            Copies::Separate => (owner.compute_wsi().unwrap(), compute.copying_on(1)),
            Copies::Graphics => (owner.graphics_output(), factory::Families::new(0, 0, true)),
        };
        let f = (device.fp_v1_0(), device.fp_v1_2());
        let feed = Feed::new(
            handle,
            f.0.create_semaphore,
            f.0.destroy_semaphore,
            f.1.get_semaphore_counter_value,
        );
        Factory {
            parent: None,
            display: None,
            health: Default::default(),
            families,
            first_slots: 0,
            packed: false,
            uses: Default::default(),
            claim: None,
            unadvertised: false,
            timed: false,
            dma_buf: false,
            get_proc: device_proc,
            interrupt: Default::default(),
            device,
            host: None,
            feed: Arc::new(feed),
            clock: None,
            support: support::Queries::load(&instance, vk::PhysicalDevice::null()).unwrap(),
            lateness: Default::default(),
            memory: Default::default(),
            queues: vec![queue(9)],
            application_families: vec![0],
            foreign: Default::default(),
            graphics: 0,
            compute: 2,
            wsi_copy: None,
            private_graphics: true,
            set_data,
            private: Arc::new(private),
            deferred: true,
            independent: true,
            uncompressed: false,
            group_size: None,
            backend: None,
            layouts: Arc::new(Layouts::default()),
        }
    }
}

fn swapchain() -> vk::SwapchainKHR {
    vk::SwapchainKHR::from_raw(77)
}

/// One managed swapchain and the game that fills it.
struct Screen {
    direct: Direct,
    /// The game's signals: an image is free, and a frame is drawn.
    game: [vk::Semaphore; 2],
    /// The generator's timeline.
    generator: vk::Semaphore,
    steps: u64,
}

impl Screen {
    fn open(copies: Copies, uses: first::Uses) -> Self {
        let mut owner = factory(copies);
        owner.uses = uses;
        owner.first_slots = if uses.count() == 0 { 0 } else { 4 };
        let owner = Arc::new(owner);
        let d = &owner.device;
        let mut resources = Storage::default();
        let app = vk::SwapchainCreateInfoKHR::default().image_extent(EXTENT);
        let f = d.fp_v1_0();
        let commands = Commands {
            timeline: Timeline {
                create: f.create_semaphore,
                destroy: f.destroy_semaphore,
            },
            submit: f.queue_submit,
            counter: None,
            import: None,
        };
        // SAFETY: a simulated device that nothing else uses.
        unsafe {
            let pool = Pool::create(3, owner.private.clone(), None, commands).unwrap();
            if owner.split().is_some() {
                resources.transfer = Some(copy::Transfer::Image);
            }
            let Storage {
                handles,
                slots,
                sources,
                targets,
                bridges,
                ..
            } = &mut resources;
            for slot in slots {
                slot.allocate(handles, &owner, &app).unwrap();
            }
            for index in 0..7 {
                let finish = (copies == Copies::Separate).then(|| Transition {
                    command: vk::CommandBuffer::from_raw(90 + index),
                    ready: handles.semaphore(d).unwrap(),
                });
                targets.push(Destination {
                    image: vk::Image::from_raw(100 + index),
                    copied: handles.semaphore(d).unwrap(),
                    finish,
                    presented: handles.fence(d).unwrap(),
                    pending: false,
                });
                driver(|d| d.free.push_back(index as u32));
            }
            for index in 0..3 {
                sources.push(vk::Image::from_raw(200 + index));
                bridges.push(Bridge {
                    ready: handles.semaphore(d).unwrap(),
                    submitted: handles.fence(d).unwrap(),
                    pending: false,
                });
            }
            let game = [handles.semaphore(d).unwrap(), handles.semaphore(d).unwrap()];
            let generator = handles.timeline(d).unwrap();
            if uses.count() > 0 {
                let commands = (acquire as _, release as _);
                resources.first =
                    Some(First::open(&owner, commands, swapchain(), &mut resources).unwrap());
            }
            let registration = owner.layouts.track(&resources.sources).unwrap();
            Self {
                direct: Direct {
                    trace: None,
                    sampler: None,
                    aim: None,
                    pool,
                    resources,
                    registration,
                    worker: None,
                    handoffs: 0,
                    queue_drains: 0,
                    device_drains: 0,
                    extent: EXTENT,
                    outstanding: None,
                    drain_fence: None,
                    interrupt: None,
                    modes: Vec::new(),
                    prefer_mailbox: false,
                    id2: false,
                    timing: false,
                    copies: 0,
                    drained: 0,
                    completed: 0,
                    failure: None,
                    owner,
                },
                game,
                generator,
                steps: 0,
            }
        }
    }

    /// The game draws a frame and the layer reads it. Neither can fail here.
    fn source(&mut self) -> Result<Job> {
        let [free, drawn] = self.game;
        let pool = &self.direct.pool;
        // SAFETY: the frame before consumed this signal.
        let image = unsafe { pool.acquire(0, free, vk::Fence::null(), false)? };
        self.steps += 1;
        driver(|d| {
            d.wait(free, 0);
            d.signal(drawn, 0);
            d.wait(drawn, 0);
            d.signal(self.generator, self.steps);
        });
        let mut job = pool.present(image.index)?;
        job.after_source((self.generator, self.steps));
        Ok(job)
    }

    /// What the presenting thread does.
    fn stage(&mut self, job: &mut Job, real: bool) -> Result<Screens> {
        let d = &self.direct;
        let (owner, queue) = (&d.owner, d.owner.queues[0]);
        let Some(first) = &d.resources.first else {
            return Ok(Screens::default());
        };
        let mut written = Screens::default();
        if owner.uses.draws {
            if let Some(claim) = first.claim(owner)? {
                let output = claim.output;
                let next = self.steps + 1;
                let mut times = vk::TimelineSemaphoreSubmitInfo::default()
                    .signal_semaphore_values(slice::from_ref(&next));
                let signals = [self.generator, output.signal];
                let info = vk::SubmitInfo::default()
                    .push_next(&mut times)
                    .wait_semaphores(slice::from_ref(&output.acquire))
                    .signal_semaphores(&signals);
                // SAFETY: a simulated submission that keeps nothing.
                match unsafe { queue_submit(queue, 1, &info, vk::Fence::null()) } {
                    Status::SUCCESS => {
                        let by = Writer::Generator([0; 3]);
                        written.generated = Some(first.written(claim, by));
                        self.steps = next;
                    }
                    LOST => return Err(LOST),
                    _ => first.abandon(owner, claim)?,
                }
            }
        }
        if owner.uses.places && real {
            let source = (d.resources.sources[job.index() as usize], EXTENT);
            let after = (self.generator, self.steps);
            if let Some((image, point)) = first.place(owner, queue, source, after)? {
                job.after_source(point);
                written.real = Some(image);
            }
        }
        Ok(written)
    }

    fn present(&mut self, request: Request) -> Result<()> {
        let d = &mut self.direct;
        let reply: Reply = request.on_private(&d.owner.private, &d.pool, queue_present, None);
        d.record(reply).result()
    }

    /// What the worker does with a batch of one generated and one real output.
    fn deliver(
        &mut self,
        job: &mut Option<Job>,
        mut written: Screens,
        [generated, real]: [bool; 2],
    ) -> Result<()> {
        if !real {
            // SAFETY: nothing else has read this source.
            unsafe { job.take().unwrap().release(&[], vk::Fence::null()) }.result()?;
        }
        // A generated output that has no image needs a generator.
        let generated = usize::from(generated && written.generated.is_some());
        if generated == 1 {
            let image = written.take(0, generated).unwrap();
            let request = self
                .direct
                .written_request(swapchain(), image, &Default::default())?;
            self.fill()?;
            self.present(request)?;
        }
        if real {
            let request = if let Some(image) = written.take(generated, generated) {
                let request =
                    self.direct
                        .written_request(swapchain(), image, &Default::default())?;
                // SAFETY: the job waits for the copy that read the source.
                let (status, _held) = unsafe { job.take().unwrap().release_held() };
                status.result()?;
                request
            } else {
                self.direct.recycle()?;
                let job = job.take().unwrap();
                self.direct
                    .copy_job(acquire, swapchain(), job, &[], &mut |_| Ok(()))?
                    .0
            };
            self.fill()?;
            self.present(request)?;
        }
        for image in [written.generated, written.real].into_iter().flatten() {
            self.direct.skip(image)?;
        }
        Ok(())
    }

    fn fill(&self) -> Result<()> {
        let d = &self.direct;
        match &d.resources.first {
            Some(first) => first.fill(&d.owner, &d.pool, &Default::default(), &mut |_| Ok(())),
            None => Ok(()),
        }
    }

    fn batch(&mut self, shown: [bool; 2]) -> Result<()> {
        let mut job = self.source()?;
        let written = match self.stage(&mut job, shown[1]) {
            Ok(written) => written,
            Err(error) => return Err(self.direct.stop(error)),
        };
        let mut job = Some(job);
        self.deliver(&mut job, written, shown).map_err(|error| {
            let error = self.direct.stop(error);
            if let Some(job) = job.take().filter(|_| error != LOST) {
                // SAFETY: as above.
                let _ = unsafe { job.release(&[], vk::Fence::null()) };
            }
            error
        })
    }
}

/// The real copy was accepted but never handed over. Its binary signaled
/// first, and the fallback source release failed before waiting on its timeline.
#[test]
fn closing_joins_both_placement_signals_after_an_aborted_batch() {
    DRIVER.set(Driver::default());
    let uses = first::Uses {
        draws: false,
        places: true,
    };
    let mut screen = Screen::open(Copies::Compute, uses);
    screen.batch([false, true]).unwrap();
    let mut job = screen.source().unwrap();
    let d = &mut screen.direct;
    let first = d.resources.first.as_ref().unwrap();
    let source = (d.resources.sources[job.index() as usize], EXTENT);
    let after = (screen.generator, screen.steps);
    let (_written, point) = first
        .place(&d.owner, d.owner.queues[0], source, after)
        .unwrap()
        .unwrap();
    job.after_source(point);
    driver(|d| {
        assert_eq!(d.timelines.insert(point.0, point.1 - 1), Some(point.1));
        d.delayed = Some(point);
        d.fail = Some((d.calls + 1..d.calls + 3, MEMORY));
    });
    // SAFETY: the accepted copy consumed the source waits.
    assert_eq!(unsafe { job.release(&[], vk::Fence::null()) }, MEMORY);
    driver(|d| assert_eq!(d.delayed, Some(point)));
    d.end(Status::SUCCESS, Some(release), swapchain()).unwrap();
    driver(|d| {
        assert!(d.delayed.is_none());
        assert!(d.taken.is_empty() && d.faults.is_empty(), "{:?}", d.faults);
    });
}

/// Every kind of batch after every other one, up to the first error. Returns
/// how many calls could fail.
fn run(copies: Copies, uses: first::Uses, fail: Option<(std::ops::Range<usize>, Status)>) -> usize {
    let label = format!("{copies:?} {uses:?} {fail:?}");
    let last = fail.as_ref().map(|(at, _)| at.end);
    DRIVER.set(Driver {
        fail,
        ..Driver::default()
    });
    let mut screen = Screen::open(copies, uses);
    let kinds = [[true, true], [false, true], [true, false], [false, false]];
    let result = [0, 1, 0, 2, 0, 3, 1, 1, 2, 2, 3, 1, 0, 0, 0]
        .into_iter()
        .try_for_each(|kind: usize| screen.batch(kinds[kind]));
    let (calls, idle) = driver(|d| (d.calls, if d.lost { LOST } else { Status::SUCCESS }));
    let ended = screen.direct.end(idle, Some(release), swapchain());
    if last.is_none() {
        assert_eq!(result, Ok(()), "{label}");
    }
    driver(|d| {
        assert!(d.faults.is_empty(), "{label}: {:?}", d.faults);
        // An error while it ends keeps the objects instead.
        if last.is_none_or(|last| last <= calls) || d.lost {
            assert_eq!(ended, Ok(()), "{label}");
        }
        if ended.is_ok() && !d.lost {
            assert!(d.taken.is_empty(), "{label}: {:?} are lost", d.taken);
        }
        d.calls
    })
}

#[test]
fn every_way_to_the_screen_survives_an_error_at_every_call() {
    for copies in [Copies::Compute, Copies::Separate, Copies::Graphics] {
        for bits in 0..4 {
            let uses = first::Uses {
                draws: bits & 1 != 0,
                places: bits & 2 != 0,
            };
            // Only compute output holds images ahead.
            if copies == Copies::Graphics && bits != 0 {
                continue;
            }
            let calls = run(copies, uses, None);
            for at in 1..=calls {
                run(copies, uses, Some((at..at + 1, LOST)));
                run(
                    copies,
                    uses,
                    Some((at..at + 1, Status::ERROR_OUT_OF_DATE_KHR)),
                );
                for count in 1..=6 {
                    run(copies, uses, Some((at..at + count, MEMORY)));
                }
            }
        }
    }
}

/// Both ends of the swapchain name the same reason. The game presents without
/// a semaphore, and the driver refuses the submission that stands in for it.
#[test]
fn an_acquire_after_a_failed_present_gets_the_error_of_that_present() {
    for error in [MEMORY, LOST] {
        DRIVER.set(Driver::default());
        let mut screen = Screen::open(Copies::Compute, first::Uses::default());
        let free = screen.game[0];
        let next = |screen: &Screen| {
            // SAFETY: the signal of the acquisition before was waited on.
            unsafe {
                screen
                    .direct
                    .pool
                    .acquire(0, free, vk::Fence::null(), false)
            }
        };
        let image = next(&screen).unwrap().index;
        driver(|d| {
            d.wait(free, 0);
            d.fail = Some((d.calls + 1..d.calls + 3, error));
        });
        let registry = crate::registry::Registry::<()>::default();
        registry.publish(swapchain(), Some(())).unwrap();
        let (handles, images) = ([swapchain()], [image]);
        let info = vk::PresentInfoKHR::default()
            .swapchains(&handles)
            .image_indices(&images);
        let lower = present::Lower {
            present: queue_present,
            submit: queue_submit,
        };
        let queue = screen.direct.owner.queues[0];
        // SAFETY: a simulated queue, and arrays that live through the call.
        let status = unsafe {
            present::dispatch(queue, &info, &lower, &registry, |(), call| {
                screen.direct.take_source(&call).err().unwrap()
            })
        };
        assert_eq!(status, error);
        assert_eq!(next(&screen), Err(error));
    }
}

#[test]
fn a_timing_report_without_a_target_can_use_an_image_held_ahead() {
    use output::id::{Metadata, Timing};
    DRIVER.set(Driver::default());
    let mut screen = Screen::open(
        Copies::Compute,
        first::Uses {
            draws: true,
            places: true,
        },
    );
    screen.fill().unwrap();
    let images = screen.direct.resources.first.as_deref();
    let mut metadata = Metadata::default();
    assert!(first::held_for(images, &metadata).is_some());
    let target = Timing::absolute(5, 1, 4);
    metadata.aim(Some(target));
    assert!(first::held_for(images, &metadata).is_none());
    metadata.aim(Some(target.report()));
    assert!(metadata.timed());
    assert!(first::held_for(None, &metadata).is_none());
    let held = first::held_for(images, &metadata).expect("a report sets no deadline");
    let owner = &screen.direct.owner;
    let claim = held.claim(owner).unwrap().expect("ready image");
    held.abandon(owner, claim).unwrap();
    screen
        .direct
        .end(Status::SUCCESS, Some(release), swapchain())
        .unwrap();
    driver(|d| assert!(d.taken.is_empty() && d.faults.is_empty()));
}

/// A hidden window gives no image back. No route ends the swapchain for that.
#[test]
fn the_shared_worker_waits_longer_than_the_drain_limit_for_an_image() {
    DRIVER.set(Driver::default());
    let mut screen = Screen::open(Copies::Graphics, first::Uses::default());
    let hidden = driver(|d| mem::take(&mut d.free));
    let job = screen.source().unwrap();
    let begun = std::time::Instant::now();
    let limit = std::time::Duration::from_nanos(TIMEOUT + TIMEOUT / 20);
    let (request, ..) = screen
        .direct
        .copy_job(acquire, swapchain(), job, &[], &mut |_| {
            if begun.elapsed() > limit {
                driver(|d| d.free.clone_from(&hidden));
            }
            Ok(())
        })
        .unwrap();
    screen.present(request).unwrap();
}
