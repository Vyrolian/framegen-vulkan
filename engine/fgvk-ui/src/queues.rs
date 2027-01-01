//! Preview the available queues in a separate process. A matching live
//! report takes precedence over a preview of the same automatic setting.
use crate::config::{CopyQueue, Output};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Active {
    pub profile: u64,
    pub gpu: u64,
    pub output: Output,
    pub copies: CopyQueue,
    pub buffered: bool,
    pub automatic: u8,
    pub device: Option<Device>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    pub separate: bool,
    pub overlapped: Option<u64>,
    pub anti_target: bool,
}

impl Device {
    fn read(line: &str, context: u64) -> Option<Self> {
        let mut words = line
            .strip_prefix("fgvk-device-v1 ")?
            .split_ascii_whitespace();
        if words.next()?.parse::<u64>().ok()? != context {
            return None;
        }
        let separate = match words.next()? {
            "separate" => true,
            "game" => false,
            _ => return None,
        };
        let overlapped = match words.next()? {
            "off" => None,
            n if separate => Some(n.parse().ok()?),
            _ => return None,
        };
        let anti_target = bit(words.next()?)?;
        words.next().is_none().then_some(Self {
            separate,
            overlapped,
            anti_target,
        })
    }

    pub fn label(self) -> String {
        let mut label = if self.separate {
            String::from("Separate presentation device")
        } else {
            String::from("Game device")
        };
        if let Some(n) = self.overlapped {
            label.push_str(&format!(" · Overlapped submissions {n}"));
        }
        if self.anti_target {
            label.push_str(" · Anti-Lag input timing");
        }
        label
    }
}

fn bit(s: &str) -> Option<bool> {
    match s {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

impl Active {
    pub fn read(snapshot: &str) -> Option<Self> {
        // Several past windows may precede the current one. Never take
        // the route of a previous window when the new one lacks a report.
        let mut lines = snapshot.lines().rev();
        let mut device = None;
        let routes = lines.find(|l| {
            if l.starts_with("fgvk-device-v1 ") {
                device = Some(*l);
            }
            l.starts_with("fgvk-queues-v1 ") || l.contains("operation=pacing-profile ")
        })?;
        let mut words = routes
            .strip_prefix("fgvk-queues-v1 ")?
            .split_ascii_whitespace();
        let context = words.next()?.parse::<u64>().ok()?;
        let header = lines.next()?;
        if !header.contains("operation=pacing-profile ")
            || !header
                .split_ascii_whitespace()
                .any(|w| w.strip_prefix("context=").and_then(|v| v.parse().ok()) == Some(context))
        {
            return None;
        }
        let profile = words.next()?.parse().ok()?;
        let gpu = words.next()?.parse().ok()?;
        let output = match words.next()? {
            "Compute" => Output::Compute,
            "Graphics" => Output::Graphics,
            "Dmabuf" => Output::Dmabuf,
            _ => return None,
        };
        let copies = match words.next()? {
            "Encode" => CopyQueue::Encode,
            "Transfer" => CopyQueue::Transfer,
            "Compute" => CopyQueue::Compute,
            "Graphics" => CopyQueue::Graphics,
            _ => return None,
        };
        let buffered = bit(words.next()?)?;
        let automatic = words.next()?.parse().ok()?;
        (automatic <= 7 && words.next().is_none()).then_some(Self {
            profile,
            gpu,
            output,
            copies,
            buffered,
            automatic,
            device: device.and_then(|line| Device::read(line, context)),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Card {
    pub name: String,
    pub nvidia: bool,
    pub compute: bool,
    pub encode: bool,
    pub transfer: bool,
    pub dmabuf: bool,
}

impl Card {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.strip_prefix("queues-v1 ")?.splitn(6, ' ');
        let nvidia = bit(fields.next()?)?;
        let compute = bit(fields.next()?)?;
        let encode = bit(fields.next()?)? && nvidia && compute;
        let transfer = bit(fields.next()?)? && compute;
        let dmabuf = bit(fields.next()?)?;
        let name = fields.next()?.trim();
        (!name.is_empty()).then(|| Self {
            name: name.into(),
            nvidia,
            compute,
            encode,
            transfer,
            dmabuf,
        })
    }

    pub fn matches(&self, gpu: u64) -> bool {
        crate::tuning::name_id(&self.name) == gpu
    }

    pub fn auto_output(&self) -> Output {
        if self.compute {
            Output::Compute
        } else {
            Output::Graphics
        }
    }

    pub fn copies(&self, output: Output, mode: CopyQueue) -> CopyQueue {
        match output {
            Output::Graphics => CopyQueue::Graphics,
            Output::Dmabuf => CopyQueue::Compute,
            _ => match mode {
                CopyQueue::Graphics => CopyQueue::Graphics,
                CopyQueue::Encode | CopyQueue::Auto if self.encode => CopyQueue::Encode,
                CopyQueue::Transfer if self.transfer => CopyQueue::Transfer,
                CopyQueue::Auto if !self.nvidia && self.transfer => CopyQueue::Transfer,
                _ => CopyQueue::Compute,
            },
        }
    }

    pub fn buffer_auto(&self, output: Output, copies: CopyQueue) -> bool {
        // A graphics real-frame copy can still leave worker copies on compute.
        self.nvidia
            && output != Output::Graphics
            && matches!(copies, CopyQueue::Graphics | CopyQueue::Compute)
    }
}

#[derive(Default)]
pub struct Probe {
    cards: Option<Vec<Card>>,
    request: Option<Receiver<Option<Vec<Card>>>>,
    failed: bool,
    /// Scope of edits on the global page, independent of discovery order.
    pub editing: Option<String>,
}

fn probe() -> Option<Vec<Card>> {
    let helper = crate::launch::cli_helper()?;
    let mut radv = std::env::var("RADV_EXPERIMENTAL").unwrap_or_default();
    if !radv.split(',').any(|s| s == "transfer_queue") {
        if !radv.is_empty() {
            radv.push(',');
        }
        radv.push_str("transfer_queue");
    }
    let report = Command::new(helper)
        .arg("queue-options")
        .env("RADV_EXPERIMENTAL", radv)
        .env("DISABLE_FGVK", "1")
        .env_remove("ENABLE_FGVK")
        .output();
    match report {
        Ok(result) if result.status.success() => Some(
            String::from_utf8_lossy(&result.stdout)
                .lines()
                .filter_map(Card::parse)
                .collect(),
        ),
        _ => None,
    }
}

impl Probe {
    /// A failed probe cannot establish that a saved device is disconnected.
    pub fn detected(&self) -> Option<&[Card]> {
        self.cards.as_deref().filter(|_| !self.failed)
    }

    #[cfg(test)]
    pub fn with_report(report: &str) -> Self {
        Self {
            cards: Some(
                report
                    .lines()
                    .map(|line| Card::parse(line).unwrap())
                    .collect(),
            ),
            ..Self::default()
        }
    }

    pub fn refresh(&mut self, ctx: &egui::Context) {
        if self.request.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.request = Some(rx);
        self.cards = None;
        std::thread::spawn(move || {
            let _ = tx.send(probe());
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<&[Card]> {
        if let Some(rx) = &self.request {
            match rx.try_recv() {
                Ok(Some(cards)) => {
                    self.cards = Some(cards);
                    self.failed = false;
                    self.request = None;
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.cards = Some(Vec::new());
                    self.failed = true;
                    self.request = None;
                }
                Err(TryRecvError::Empty) => return None,
            }
        } else if self.cards.is_none() {
            self.refresh(ctx);
        }
        self.cards.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_follows_queue_gpu_and_output() {
        let nv = Card::parse("queues-v1 1 1 1 1 1 NVIDIA Test").unwrap();
        let amd = Card::parse("queues-v1 0 1 0 1 1 AMD Test").unwrap();
        let legacy = Card::parse("queues-v1 1 0 0 0 0 Old").unwrap();
        let active = crate::tuning::name_id(&nv.name);
        assert!(nv.matches(active));
        assert!(!amd.matches(active));
        assert_eq!(legacy.auto_output(), Output::Graphics);
        assert!(!legacy.encode);
        assert_eq!(
            nv.copies(Output::Compute, CopyQueue::Auto),
            CopyQueue::Encode
        );
        assert_eq!(
            amd.copies(Output::Compute, CopyQueue::Auto),
            CopyQueue::Transfer
        );
        assert_eq!(
            nv.copies(Output::Dmabuf, CopyQueue::Auto),
            CopyQueue::Compute
        );
        assert!(!nv.buffer_auto(Output::Compute, CopyQueue::Transfer));
        assert!(nv.buffer_auto(Output::Compute, CopyQueue::Compute));
        assert!(!amd.buffer_auto(Output::Compute, CopyQueue::Compute));
        assert!(!nv.buffer_auto(Output::Graphics, CopyQueue::Graphics));
        assert_eq!(
            Card::parse("queues-v1 1 1 0 1 0 Test")
                .unwrap()
                .copies(Output::Compute, CopyQueue::Auto),
            CopyQueue::Compute
        );
    }

    #[test]
    fn freshest_window_must_have_a_matching_route() {
        let header =
            "framegen-vulkan: present diagnostics: operation=pacing-profile version=2 context=5";
        let snapshot = format!("{header}\nfgvk-queues-v1 5 99 10 Compute Encode 0 7\n");
        assert_eq!(
            Active::read(&snapshot),
            Some(Active {
                profile: 99,
                gpu: 10,
                output: Output::Compute,
                copies: CopyQueue::Encode,
                buffered: false,
                automatic: 7,
                device: None
            })
        );
        assert_eq!(Active::read(&format!("{snapshot}{header}\n")), None);
        assert_eq!(Active::read(&snapshot.replace("v1 5", "v1 4")), None);
        let read = |tail| {
            Active::read(&format!("{snapshot}fgvk-device-v1 {tail}\n"))
                .unwrap()
                .device
        };
        assert_eq!(
            read("5 separate 8 1"),
            Some(Device {
                separate: true,
                overlapped: Some(8),
                anti_target: true
            })
        );
        assert_eq!(
            read("5 game off 0"),
            Some(Device {
                separate: false,
                overlapped: None,
                anti_target: false
            })
        );
        assert_eq!(read("4 separate 1 1"), None);
        assert_eq!(read("5 game 42 1"), None);
    }
}
