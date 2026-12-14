//! CLI application for flashing multiple drives concurrently.

mod localize;

use anyhow::{Context, anyhow};
use clap::{ArgAction, ArgMatches, Command, builder::Arg};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use popsicle::{Progress, mnt, process};
use std::{
    fs::File,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, atomic::AtomicBool, mpsc},
    thread,
};

static ARG_IMAGE: LazyLock<String> = LazyLock::new(|| fl!("arg-image"));
static ARG_DISKS: LazyLock<String> = LazyLock::new(|| fl!("arg-disks"));

fn main() {
    localize::init();

    let matches = Command::new(env!("CARGO_PKG_NAME"))
        .about(env!("CARGO_PKG_DESCRIPTION"))
        .version(env!("CARGO_PKG_VERSION"))
        .arg(Arg::new(&**ARG_IMAGE).help(&fl!("arg-image-desc")).required(true))
        .arg(Arg::new(&**ARG_DISKS).help(&fl!("arg-disks-desc")).num_args(1..))
        .arg(
            Arg::new("all")
                .help(&fl!("arg-all-desc"))
                .short('a')
                .long("all")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("check")
                .help(&fl!("arg-check-desc"))
                .short('c')
                .long("check")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("unmount")
                .help(&fl!("arg-unmount-desc"))
                .short('u')
                .long("unmount")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("yes")
                .help(&fl!("arg-yes-desc"))
                .short('y')
                .long("yes")
                .action(ArgAction::SetTrue),
        )
        .get_matches();

    if let Err(why) = run(matches) {
        eprintln!("popsicle: {}", why);
        for source in why.chain().skip(1) {
            eprintln!("    {}: {}", fl!("error-caused-by"), source);
        }

        std::process::exit(1);
    }
}

fn run(matches: ArgMatches) -> anyhow::Result<()> {
    let image_path =
        matches.get_one::<String>(&ARG_IMAGE).with_context(|| fl!("error-image-not-set"))?;

    let image =
        File::open(image_path).with_context(|| fl!("error-image-open", image_path = image_path))?;

    let image_size = image
        .metadata()
        .map(|x| x.len())
        .with_context(|| fl!("error-image-metadata", image_path = image_path))?;

    let mut disk_args = Vec::new();
    if matches.get_flag("all") {
        popsicle::get_disk_args(&mut disk_args).with_context(|| fl!("error-disks-fetch"))?;
    } else if let Some(disks) = matches.get_many::<String>(&ARG_DISKS) {
        disk_args.extend(disks.map(PathBuf::from).map(Box::from));
    }

    if disk_args.is_empty() {
        return Err(anyhow!(fl!("error-no-disks-specified")));
    }

    let mounts = mnt::get_submounts(Path::new("/")).with_context(|| fl!("error-reading-mounts"))?;

    let disks =
        popsicle::disks_from_args(disk_args.into_iter(), &mounts, matches.get_flag("unmount"))
            .with_context(|| fl!("error-opening-disks"))?;

    let is_tty = io::stdout().is_terminal();

    if is_tty && !matches.get_flag("yes") {
        eprintln!("{}", fl!("question", image_path = image_path));
        for (path, _) in &disks {
            eprintln!(" - {}", path.display());
        }
        eprint!("{}: ", fl!("yn"));
        io::stderr().flush()?;

        let mut confirm = String::new();
        io::stdin().read_line(&mut confirm)?;

        if confirm.trim() != fl!("y") && confirm.trim() != "yes" {
            return Err(anyhow!(fl!("error-exiting")));
        }
    }

    let check = matches.get_flag("check");

    // If this is a TTY, display a progress bar. If not, display machine-readable info.
    if is_tty {
        println!();

        let style = ProgressStyle::with_template(
             "{msg}: {decimal_bytes} / {decimal_total_bytes} {wide_bar} {percent} % {decimal_bytes_per_sec} {eta}",
        )
        .expect("valid template");

        let multi = MultiProgress::with_draw_target(ProgressDrawTarget::stdout());
        let mut targets = Vec::new();

        for (disk_path, disk) in disks {
            let bar = multi.add(
                ProgressBar::new(image_size)
                    .with_style(style.clone())
                    .with_message(format!("W {}", disk_path.display())),
            );

            targets.push((disk, InteractiveProgress::new(bar, disk_path)));
        }

        process(&image, targets, &AtomicBool::new(false), check)?;
    } else {
        let (etx, erx) = mpsc::channel();
        let mut paths = Vec::new();
        let mut targets = Vec::new();

        for (disk_path, disk) in disks {
            let pb = MachineProgress::new(paths.len(), etx.clone());
            paths.push(disk_path);
            targets.push((disk, pb));
        }

        drop(etx);

        thread::scope(|scope| {
            scope.spawn(|| machine_output(erx, &paths, image_size));
            process(&image, targets, &AtomicBool::new(false), check)
        })?;
    }

    Ok(())
}

/// An event for creating a machine-readable output
pub enum Event {
    Message(usize, Box<str>),
    Finished(usize),
    Set(usize, u64),
}

/// Tracks progress
pub struct MachineProgress {
    id: usize,
    handle: mpsc::Sender<Event>,
}

impl MachineProgress {
    pub fn new(id: usize, handle: mpsc::Sender<Event>) -> Self {
        Self { id, handle }
    }
}

impl Progress for MachineProgress {
    fn message(&mut self, kind: &str, message: &str) {
        let _ = self.handle.send(Event::Message(
            self.id,
            if message.is_empty() { kind.into() } else { [kind, " ", message].concat().into() },
        ));
    }

    fn finish(&mut self) {
        let _ = self.handle.send(Event::Finished(self.id));
    }

    fn set(&mut self, written: u64) {
        let _ = self.handle.send(Event::Set(self.id, written));
    }
}

pub struct InteractiveProgress {
    bar: ProgressBar,
    path: Box<Path>,
}

impl InteractiveProgress {
    pub fn new(bar: ProgressBar, path: Box<Path>) -> Self {
        Self { bar, path }
    }
}

impl Progress for InteractiveProgress {
    fn message(&mut self, kind: &str, message: &str) {
        self.bar.set_message(format!("{} {}: {}", kind, self.path.display(), message));
    }

    fn finish(&mut self) {
        self.bar.finish();
    }

    fn set(&mut self, written: u64) {
        self.bar.set_position(written);
    }
}

/// Writes a machine-friendly output, when this program is being piped into another.
fn machine_output(rx: mpsc::Receiver<Event>, paths: &[Box<Path>], image_size: u64) {
    let stdout = io::stdout();
    let stdout = &mut stdout.lock();

    let _ = writeln!(stdout, "Size({image_size})");
    for path in paths {
        let _ = writeln!(stdout, "Device(\"{}\")", path.display());
    }

    for event in rx {
        let _ = match event {
            Event::Message(id, message) => {
                writeln!(stdout, "Message(\"{}\",\"{}\")", paths[id].display(), message)
            }
            Event::Finished(id) => writeln!(stdout, "Finished(\"{}\")", paths[id].display()),
            Event::Set(id, written) => {
                writeln!(stdout, "Set(\"{}\",{})", paths[id].display(), written)
            }
        };
    }
}
