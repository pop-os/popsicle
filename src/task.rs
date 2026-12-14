use anyhow::Context;
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    os::unix::fs::FileExt,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Alignment for `O_DIRECT`
const ALIGN: usize = 4096;
const CHUNK: usize = 1024 * 1024;

pub trait Progress {
    fn message(&mut self, kind: &str, message: &str);
    fn finish(&mut self);
    fn set(&mut self, value: u64);
}

struct Target<P: Progress> {
    file: File,
    progress: P,
}

#[derive(Clone, Copy)]
struct Job<'a> {
    image: &'a File,
    image_size: u64,
    cancel: &'a AtomicBool,
    validate: bool,
}

/// Performs the USB device flashing.
pub fn process<P: Progress + Send>(
    image: &File,
    targets: impl IntoIterator<Item = (File, P)>,
    cancel: &AtomicBool,
    validate: bool,
) -> anyhow::Result<()> {
    let image_size = image.metadata().context("failed to read the image metadata")?.len();
    let job = Job { image, image_size, cancel, validate };

    let results = std::thread::scope(|scope| {
        let handles = targets
            .into_iter()
            .map(|(file, progress)| scope.spawn(move || Target { file, progress }.run(job)))
            .collect::<Vec<_>>();

        handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });

    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("cancelled");
    }

    anyhow::ensure!(results.iter().any(Result::is_ok), "no writers left");
    Ok(())
}

impl<P: Progress> Target<P> {
    fn run(mut self, job: Job) -> anyhow::Result<()> {
        let result = self.flash(&job);
        match &result {
            Ok(()) => self.progress.finish(),
            Err(_) if job.cancel.load(Ordering::Relaxed) => (),
            Err(why) => {
                self.progress.message("E", &format!("{why:#}"));
                self.progress.finish();
            }
        }
        result
    }

    fn flash(&mut self, job: &Job) -> anyhow::Result<()> {
        let dev_size = self.file.seek(SeekFrom::End(0)).context("failed to get the drive size")?;
        let needed = job.image_size.next_multiple_of(ALIGN as u64);
        anyhow::ensure!(dev_size >= needed, "the drive is smaller than the image");

        // O_DIRECT requires aligned buffers
        let mut raw = vec![0u8; CHUNK + ALIGN];
        let start = raw.as_ptr().align_offset(ALIGN);
        let buf = &mut raw[start..start + CHUNK];

        self.for_each_chunk(job, |file, offset, want, len| {
            job.image
                .read_exact_at(&mut buf[..want], offset)
                .context("error reading from source")?;
            // Pad the last chunk with zeros up to the align boundary
            buf[want..len].fill(0);
            file.write_all_at(&buf[..len], offset)?;
            Ok(())
        })?;
        self.file.sync_all()?;

        if job.validate {
            self.progress.set(0);
            self.progress.message("V", "");
            let mut expected = vec![0u8; CHUNK];
            self.for_each_chunk(job, |file, offset, want, len| {
                job.image
                    .read_exact_at(&mut expected[..want], offset)
                    .context("error reading from source")?;
                file.read_exact_at(&mut buf[..len], offset)?;
                anyhow::ensure!(
                    expected[..want] == buf[..want],
                    "Validation failed: mismatch between source and copy"
                );
                Ok(())
            })?;
        }

        Ok(())
    }

    fn for_each_chunk(
        &mut self,
        job: &Job,
        mut f: impl FnMut(&File, u64, usize, usize) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut last = Instant::now();
        let mut offset = 0;

        while offset < job.image_size {
            anyhow::ensure!(!job.cancel.load(Ordering::Relaxed), "cancelled");
            let want = CHUNK.min((job.image_size - offset) as usize);
            let len = want.next_multiple_of(ALIGN);
            f(&self.file, offset, want, len)?;
            offset += want as u64;
            if last.elapsed() > Duration::from_millis(125) {
                last = Instant::now();
                self.progress.set(offset);
            }
        }
        self.progress.set(job.image_size);

        Ok(())
    }
}
