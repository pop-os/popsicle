// SPDX-License-Identifier: GPL-2.0-only

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use cosmic::{
    Element, Task,
    iced::{Length, Subscription},
    theme::spacing,
    widget,
};
use popsicle::{Progress, process};
use udisks2::{Client, zbus::Variant};

use crate::{
    app::ActiveView,
    fl,
    views::devices::{self, DiskDevice},
};

/// Result of a flashing run.
#[derive(Debug, Clone)]
pub struct FlashOutcome {
    /// Set when the run as a whole failed (image unreadable, no drive could be opened, ...).
    pub error: Option<String>,
    pub total: usize,
    pub failed: Vec<(Arc<DiskDevice>, String)>,
}

impl FlashOutcome {
    pub fn is_success(&self) -> bool {
        self.error.is_none() && self.failed.is_empty()
    }

    pub fn succeeded(&self) -> usize {
        if self.error.is_some() { 0 } else { self.total - self.failed.len() }
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    Finished { generation: u64, outcome: Result<FlashOutcome, String> },
}

struct Shared {
    progress: Vec<AtomicU64>,
    finished: Vec<AtomicBool>,
    validating: Vec<AtomicBool>,
    errors: Mutex<Vec<Option<String>>>,
}

struct DeviceProgress {
    shared: Arc<Shared>,
    id: usize,
}

impl Progress for DeviceProgress {
    fn message(&mut self, kind: &str, message: &str) {
        match kind {
            "E" => self.shared.errors.lock().unwrap()[self.id] = Some(message.to_string()),
            "V" => self.shared.validating[self.id].store(true, Ordering::Relaxed),
            _ => (),
        }
    }

    fn finish(&mut self) {
        self.shared.finished[self.id].store(true, Ordering::Relaxed);
    }

    fn set(&mut self, value: u64) {
        self.shared.progress[self.id].store(value, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct DeviceState {
    fraction: f32,
    speed: Option<u64>,
    finished: bool,
    validating: bool,
    error: Option<String>,
    samples: VecDeque<(Instant, u64)>,
}

struct Run {
    devices: Vec<Arc<DiskDevice>>,
    image_size: u64,
    shared: Arc<Shared>,
    cancel: Arc<AtomicBool>,
    states: Vec<DeviceState>,
}

impl Run {
    fn sample(&mut self, now: Instant) {
        let errors = self.shared.errors.lock().unwrap().clone();

        for (id, state) in self.states.iter_mut().enumerate() {
            let bytes = self.shared.progress[id].load(Ordering::Relaxed);
            state.finished = self.shared.finished[id].load(Ordering::Relaxed);
            state.validating = self.shared.validating[id].load(Ordering::Relaxed);
            state.error = errors[id].clone();

            state.fraction = if state.finished && state.error.is_none() {
                1.0
            } else if self.image_size == 0 {
                0.0
            } else {
                (bytes as f64 / self.image_size as f64).min(1.0) as f32
            };

            state.samples.push_back((now, bytes));
            while state.samples.len() > 2
                && now.duration_since(state.samples[0].0) > Duration::from_secs(3)
            {
                state.samples.pop_front();
            }

            state.speed = match (state.samples.front(), state.samples.back()) {
                (Some(&(t0, b0)), Some(&(t1, b1))) if t1 > t0 && !state.finished => {
                    let secs = t1.duration_since(t0).as_secs_f64();
                    Some((b1.saturating_sub(b0) as f64 / secs) as u64)
                }
                _ => None,
            };
        }
    }
}

#[derive(Default)]
pub struct FlashingView {
    run: Option<Run>,
    generation: u64,
    outcome: Option<Result<FlashOutcome, String>>,
}

impl FlashingView {
    /// Begin flashing `image` to `devices`.
    pub fn start(
        &mut self,
        image: PathBuf,
        image_size: u64,
        devices: Vec<Arc<DiskDevice>>,
        validate: bool,
    ) -> Task<cosmic::Action<Message>> {
        self.cancel();
        self.generation += 1;
        self.outcome = None;

        let generation = self.generation;
        let count = devices.len();

        let shared = Arc::new(Shared {
            progress: (0..count).map(|_| AtomicU64::new(0)).collect(),
            finished: (0..count).map(|_| AtomicBool::new(false)).collect(),
            validating: (0..count).map(|_| AtomicBool::new(false)).collect(),
            errors: Mutex::new(vec![None; count]),
        });

        let cancel = Arc::new(AtomicBool::new(false));

        self.run = Some(Run {
            devices: devices.clone(),
            image_size,
            shared: shared.clone(),
            cancel: cancel.clone(),
            states: (0..count).map(|_| DeviceState::default()).collect(),
        });

        cosmic::task::future(async move {
            let outcome = flash(&image, &devices, &shared, cancel, validate).await;

            Message::Finished { generation, outcome }
        })
        .map(cosmic::Action::App)
    }

    /// Stop an in-progress run. Safe to call when idle.
    pub fn cancel(&mut self) {
        if let Some(run) = self.run.take() {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Set once a run completes; the app moves to the summary view when this is `Some`.
    pub fn take_outcome(&mut self) -> Option<Result<FlashOutcome, String>> {
        self.outcome.take()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        if self.run.is_some() {
            cosmic::iced::time::every(Duration::from_millis(500)).map(|_| Message::Tick)
        } else {
            Subscription::none()
        }
    }

    pub fn update(&mut self, message: Message) {
        match message {
            Message::Tick => {
                if let Some(run) = &mut self.run {
                    run.sample(Instant::now());
                }
            }

            Message::Finished { generation, outcome } => {
                if generation == self.generation && self.run.take().is_some() {
                    self.outcome = Some(outcome);
                }
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let space = spacing();

        let header = widget::column!(
            widget::text::title2(fl!("flash-view-title")),
            widget::text::body(fl!("flash-view-description")),
        )
        .width(Length::Fill)
        .spacing(space.space_xxs);

        let list = widget::column(self.run.as_ref().into_iter().flat_map(|run| {
            run.devices.iter().zip(&run.states).map(|(device, state)| device_row(device, state))
        }))
        .spacing(space.space_xs);

        widget::column!(header, list).spacing(space.space_s).into()
    }

    pub fn footer(&self, view: &ActiveView) -> Option<Element<'_, crate::app::Message>> {
        if *view != ActiveView::Flashing {
            return None;
        }

        let cancel =
            widget::button::destructive(fl!("cancel")).on_press(crate::app::Message::Restart);

        Some(
            widget::row!(widget::space::horizontal(), cancel)
                .spacing(spacing().space_xs)
                .padding(spacing().space_xs)
                .into(),
        )
    }
}

fn device_row<'a>(device: &DiskDevice, state: &DeviceState) -> Element<'a, Message> {
    let status = if let Some(error) = &state.error {
        error.clone()
    } else if state.finished {
        fl!("task-finished")
    } else if state.validating {
        fl!("validating")
    } else if let Some(speed) = state.speed.filter(|&speed| speed > 0) {
        format!("{}/s", bytesize::ByteSize(speed).display().si())
    } else {
        String::new()
    };

    let content = widget::column!(
        widget::text::heading(device.label.clone()),
        widget::determinate_linear(state.fraction).width(Length::Fill).girth(8.0),
        widget::text::caption(status)
    )
    .spacing(spacing().space_xxs);

    widget::settings::section().add(content).into()
}

async fn flash(
    image: &Path,
    devices: &[Arc<DiskDevice>],
    shared: &Arc<Shared>,
    cancel: Arc<AtomicBool>,
    validate: bool,
) -> Result<FlashOutcome, String> {
    let copy = write_all(image, devices, shared, cancel, validate).await;

    let error = copy.err().map(|e| format!("{e:#}"));

    let errors = shared.errors.lock().unwrap();
    let failed = devices
        .iter()
        .zip(errors.iter())
        .filter_map(|(device, error)| error.clone().map(|error| (device.clone(), error)))
        .collect();

    Ok(FlashOutcome { error, total: devices.len(), failed })
}

async fn partition_paths(client: &Client, dbus_path: &str) -> anyhow::Result<Vec<String>> {
    let table = client.object(dbus_path)?.partition_table().await?;
    Ok(client
        .partitions(&table)
        .await
        .iter()
        .map(|partition| partition.inner().path().as_str().to_owned())
        .collect())
}

async fn write_all(
    image: &Path,
    devices: &[Arc<DiskDevice>],
    shared: &Arc<Shared>,
    cancel: Arc<AtomicBool>,
    validate: bool,
) -> anyhow::Result<()> {
    let source = File::open(image).context("failed to open the image")?;
    let client = devices::client().await?;

    // Unmount everything on the target drives first.
    for device in devices {
        let partitions = partition_paths(client, &device.path).await.unwrap_or_default();
        for path in std::iter::once(&device.path).chain(&partitions) {
            let _ = udisks_unmount(client, path).await;
        }
    }

    let mut targets = Vec::new();

    for (id, device) in devices.iter().enumerate() {
        match udisks_open(client, &device.path).await {
            Ok(file) => targets.push((file, DeviceProgress { shared: shared.clone(), id })),
            Err(why) => {
                shared.errors.lock().unwrap()[id] = Some(format!("{why:#}"));
                shared.finished[id].store(true, Ordering::Relaxed);
            }
        }
    }

    anyhow::ensure!(!targets.is_empty(), "none of the selected drives could be opened");

    tokio::task::spawn_blocking(move || process(&source, targets, &cancel, validate))
        .await
        .context("the flashing thread panicked")?
}

type UDisksOptions = HashMap<&'static str, Variant<'static>>;

const DBUS_TIMEOUT: Duration = Duration::from_secs(25);

async fn udisks_unmount(client: &Client, dbus_path: &str) -> anyhow::Result<()> {
    let object = client.object(dbus_path)?;

    let filesystem = match object.filesystem().await {
        Ok(filesystem) => filesystem,
        Err(udisks2::Error::Zbus(udisks2::zbus::Error::InterfaceNotFound)) => return Ok(()),
        Err(why) => return Err(why.into()),
    };

    let mut options = UDisksOptions::new();
    options.insert("force", Variant::from(true));

    let res = tokio::time::timeout(DBUS_TIMEOUT, filesystem.unmount(options)).await?;

    match res {
        Ok(()) | Err(udisks2::Error::NotMounted) => Ok(()),
        Err(err) => Err(anyhow::Error::new(err)),
    }
}

async fn udisks_open(client: &Client, dbus_path: &str) -> anyhow::Result<File> {
    let block = client.object(dbus_path)?.block().await?;

    let mut options = UDisksOptions::new();
    options.insert("flags", Variant::from(libc::O_DIRECT));

    let fd = tokio::time::timeout(DBUS_TIMEOUT, block.open_device("rw", options)).await??;

    Ok(File::from(std::os::fd::OwnedFd::from(fd)))
}
