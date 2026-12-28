//! CLI application for flashing multiple drives concurrently.

mod localize;

use anyhow::{Context, anyhow};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use popsicle::{Progress, mnt, process};
use std::{
    env,
    fs::File,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, mpsc},
    thread,
};

#[derive(Default)]
struct Args {
    image: Option<PathBuf>,
    disks: Vec<PathBuf>,
    all: bool,
    check: bool,
    unmount: bool,
    yes: bool,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut args = Args::default();
        let mut values_only = false;

        for arg in env::args_os().skip(1) {
            match arg.to_str() {
                Some("--") if !values_only => values_only = true,
                Some(long) if !values_only && long.starts_with("--") => args.set(long)?,
                Some(short) if !values_only && short.len() > 1 && short.starts_with('-') => {
                    for flag in short[1..].chars() {
                        args.set(&format!("-{flag}"))?;
                    }
                }
                _ if args.image.is_none() => args.image = Some(arg.into()),
                _ => args.disks.push(arg.into()),
            }
        }

        Ok(args)
    }

    fn set(&mut self, flag: &str) -> Result<(), String> {
        match flag {
            "-a" | "--all" => self.all = true,
            "-c" | "--check" => self.check = true,
            "-u" | "--unmount" => self.unmount = true,
            "-y" | "--yes" => self.yes = true,
            "-h" | "--help" => {
                print!("{}", help());
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => return Err(flag.to_owned()),
        }

        Ok(())
    }
}

fn usage() -> String {
    format!(
        "Usage: {} [OPTIONS] <{}> [{}]...",
        env!("CARGO_BIN_NAME"),
        fl!("arg-image"),
        fl!("arg-disks")
    )
}

fn help() -> String {
    let image = format!("<{}>", fl!("arg-image"));
    let disks = format!("[{}]...", fl!("arg-disks"));
    let width = image.chars().count().max(disks.chars().count());

    format!(
        "{}\n\n{}\n\nArguments:\n  {image:width$}  {}\n  {disks:width$}  {}\n\nOptions:\n  -a, --all      {}\n  -c, --check    {}\n  -u, --unmount  {}\n  -y, --yes      {}\n  -h, --help     Print help\n  -V, --version  Print version\n",
        env!("CARGO_PKG_DESCRIPTION"),
        usage(),
        fl!("arg-image-desc"),
        fl!("arg-disks-desc"),
        fl!("arg-all-desc"),
        fl!("arg-check-desc"),
        fl!("arg-unmount-desc"),
        fl!("arg-yes-desc"),
    )
}

fn main() {
    localize::init();

    let args = Args::parse().unwrap_or_else(|arg| {
        eprintln!(
            "error: unexpected argument '{arg}' found\n\n{}\n\nFor more information, try '--help'.",
            usage()
        );
        std::process::exit(2);
    });

    if let Err(why) = run(args) {
        eprintln!("popsicle: {}", why);
        for source in why.chain().skip(1) {
            eprintln!("    {}: {}", fl!("error-caused-by"), source);
        }

        std::process::exit(1);
    }
}

fn run(args: Args) -> anyhow::Result<()> {
    let image_arg = args.image.with_context(|| fl!("error-image-not-set"))?;
    let image_path = &image_arg.display().to_string();

    let image =
        File::open(&image_arg).with_context(|| fl!("error-image-open", image_path = image_path))?;

    let image_size = image
        .metadata()
        .map(|x| x.len())
        .with_context(|| fl!("error-image-metadata", image_path = image_path))?;

    let mut disk_args = Vec::new();
    if args.all {
        popsicle::get_disk_args(&mut disk_args).with_context(|| fl!("error-disks-fetch"))?;
    } else {
        disk_args.extend(args.disks.into_iter().map(PathBuf::into_boxed_path));
    }

    if disk_args.is_empty() {
        return Err(anyhow!(fl!("error-no-disks-specified")));
    }

    let mounts = mnt::get_submounts(Path::new("/")).with_context(|| fl!("error-reading-mounts"))?;

    let disks = popsicle::disks_from_args(disk_args.into_iter(), &mounts, args.unmount)
        .with_context(|| fl!("error-opening-disks"))?;

    let is_tty = io::stdout().is_terminal();

    if is_tty && !args.yes {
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

    let check = args.check;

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
