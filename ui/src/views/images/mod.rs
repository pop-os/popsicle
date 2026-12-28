// SPDX-License-Identifier: GPL-2.0-only

use blake2::Blake2b512;
use cosmic::{
    Element, Task,
    dialog::file_chooser::{self, FileFilter},
    iced::{Alignment, Length},
    theme::spacing,
    widget,
};
use md5::Md5;
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};
use url::Url;

use crate::{
    app::{self, ActiveView},
    fl,
    hash::{HashResult, hasher},
    views::images::{
        dnd::DroppedFiles,
        style::{colored_text_input, drag_area_active},
    },
};

pub mod dnd;
pub mod style;

#[derive(Debug, Default)]
pub struct ImageEntry {
    file: Option<File>,
    path: Option<PathBuf>,
    size: u64,
}

impl ImageEntry {
    pub fn is_loaded(&self) -> bool {
        self.file.is_some() && self.path.is_some() && self.size > 0
    }

    pub fn name(&self) -> Option<String> {
        let Some(path) = &self.path else {
            return None;
        };

        let file_name = path.file_name()?;

        Some(file_name.to_string_lossy().to_string())
    }

    pub fn size_str(&self) -> String {
        bytesize::ByteSize(self.size).display().si().to_string()
    }
}

pub struct ImagesView {
    image: ImageEntry,
    error: Option<String>,
    hashes: Vec<String>,
    selected_hash: usize,
    hash_input: String,
    dragging: bool,
    hash_result: Option<HashResult>,
    validate: bool,
    checksums: HashMap<usize, String>,
}

#[derive(Debug, Clone)]
pub enum Message {
    SetHash(usize),
    HashInput(String),
    CheckHash,
    ChooseImage,
    HashCalculated { path: PathBuf, algorithm: usize, result: Result<String, String> },
    ToggleValidate(bool),

    FileDropped(PathBuf),
    FileTransfer(String),
    DropFailed,
    DragEntered,
    DragLeft,

    FilePicked(Url),
    PickCancelled,
    PickFailed,
}

impl ImagesView {
    pub fn new() -> Self {
        Self {
            image: ImageEntry::default(),
            error: None,
            hashes: vec![
                fl!("none"),
                "SHA512".into(),
                "SHA256".into(),
                "SHA1".into(),
                "MD5".into(),
                "BLAKE2b".into(),
            ],
            selected_hash: 0,
            hash_input: String::new(),
            dragging: false,
            hash_result: None,
            validate: false,
            checksums: HashMap::new(),
        }
    }

    pub fn image_path(&self) -> Option<&Path> {
        self.image.path.as_deref()
    }

    pub fn image_size(&self) -> u64 {
        self.image.size
    }

    pub fn validate(&self) -> bool {
        self.validate
    }

    pub fn view<'a>(&'a self) -> Element<'a, Message> {
        let image_selected = self.image.is_loaded();

        widget::column::with_capacity(5)
            .push(self.instructions())
            .push(self.image_drop_area(image_selected))
            .push_maybe(image_selected.then(|| self.hash_section()))
            .push_maybe(self.error.as_deref().map(widget::text::caption))
            .push_maybe(image_selected.then(|| self.validate_section()))
            .align_x(Alignment::Center)
            .spacing(spacing().space_xs)
            .into()
    }

    fn instructions(&self) -> Element<'_, Message> {
        let title = widget::text::title2(fl!("image-view-title"));
        let description = widget::text::body(fl!("image-view-description"));

        widget::column!(title, description).width(Length::Fill).spacing(spacing().space_xxs).into()
    }

    fn image_drop_area(&self, image_selected: bool) -> Element<'_, Message> {
        let drop_icon = widget::icon::from_name(if self.dragging {
            "document-save-symbolic"
        } else if image_selected {
            "drive-optical-symbolic"
        } else {
            "document-open-symbolic"
        })
        .size(40)
        .symbolic(true);

        let drop_title = widget::text::heading(if self.dragging {
            fl!("drop-iso-here")
        } else if image_selected {
            self.image.name().unwrap_or(fl!("image-selected"))
        } else {
            fl!("drop-iso-file-here")
        })
        .align_x(Alignment::Center);

        let drop_description = widget::text::caption(if self.dragging {
            fl!("release-to-use-image")
        } else if image_selected {
            self.image.size_str()
        } else {
            fl!("choose-a-file")
        })
        .align_x(Alignment::Center);

        let choose_image_label =
            if image_selected { fl!("change-image-button") } else { fl!("choose-image-button") };

        let choose_image_button =
            widget::button::standard(choose_image_label).on_press(Message::ChooseImage);

        let image_content =
            widget::column!(drop_icon, drop_title, drop_description, choose_image_button)
                .align_x(Alignment::Center)
                .spacing(spacing().space_xs);

        let mut drop_container = widget::container(image_content)
            .center_x(Length::Fill)
            .center_y(200)
            .padding(spacing().space_m)
            .class(cosmic::theme::Container::Card);

        if self.dragging {
            drop_container = drop_container.style(drag_area_active);
        }

        widget::DndDestination::for_data::<DroppedFiles>(drop_container, |data, _action| {
            let Some(data) = data else {
                return Message::DropFailed;
            };

            let Some(path) = data.paths.into_iter().next() else {
                return Message::DropFailed;
            };

            Message::FileDropped(path)
        })
        .on_file_transfer(Message::FileTransfer)
        .on_enter(|_, _, _| Message::DragEntered)
        .on_leave(|| Message::DragLeft)
        .into()
    }

    fn hash_section(&self) -> Element<'_, Message> {
        let hash_label = widget::text::body(fl!("hash-label")).font(cosmic::font::bold());

        let hash_dropdown =
            widget::dropdown(&self.hashes, Some(self.selected_hash), Message::SetHash);

        let show_hash_input = self.selected_hash > 0;

        let mut hash_text_input = widget::text_input("", &self.hash_input).width(Length::Fill);

        if let Some(hash_result) = self.hash_result {
            hash_text_input = hash_text_input.style(colored_text_input(hash_result));
        }

        if show_hash_input {
            hash_text_input =
                hash_text_input.on_input(Message::HashInput).on_paste(Message::HashInput);
        }

        match self.hash_result {
            Some(HashResult::Checking) => {
                hash_text_input = hash_text_input
                    .trailing_icon(widget::indeterminate_circular().size(16.0).into());
            }

            Some(HashResult::Match) => {}

            Some(HashResult::Mismatch | HashResult::Error) => {
                hash_text_input = hash_text_input.error("");
            }

            None => {}
        }

        let hash_check_enabled =
            self.selected_hash > 0 && !matches!(self.hash_result, Some(HashResult::Checking));

        let hash_check_button = widget::button::standard(fl!("check-label"))
            .on_press_maybe(hash_check_enabled.then_some(Message::CheckHash));

        let hash_row = widget::row::with_capacity(4)
            .push(hash_label)
            .push(hash_dropdown)
            .push(widget::space::horizontal())
            .push_maybe(show_hash_input.then_some(hash_check_button))
            .spacing(spacing().space_xxs)
            .align_y(Alignment::Center);

        let hash_content = widget::column::with_capacity(2)
            .push_maybe(show_hash_input.then_some(hash_text_input))
            .push(hash_row)
            .align_x(Alignment::Center)
            .spacing(spacing().space_xxs);

        widget::settings::section().add(hash_content).into()
    }

    fn validate_section(&self) -> Element<'_, Message> {
        let validate = widget::settings::item::builder(fl!("validate"))
            .toggler(self.validate, Message::ToggleValidate);

        widget::settings::section().add(validate).into()
    }

    pub fn footer(&self, view: &ActiveView) -> Option<Element<'_, app::Message>> {
        let can_press = *view == ActiveView::Images && self.image.is_loaded();

        let next = widget::button::suggested(fl!("next"))
            .on_press_maybe(can_press.then_some(app::Message::Next));

        let row = widget::row!(widget::space::horizontal(), next)
            .spacing(spacing().space_xs)
            .padding(spacing().space_xs)
            .into();

        Some(row)
    }

    pub fn update(&mut self, message: Message) -> Option<Task<cosmic::Action<Message>>> {
        match message {
            Message::SetHash(idx) => {
                self.selected_hash = idx;
                self.hash_result = None;
            }

            Message::HashInput(text) => {
                self.hash_input = text;
                self.hash_result = None;
            }

            Message::CheckHash => return self.check_hash(),

            Message::HashCalculated { path, algorithm, result } => {
                self.hash_calculated(path, algorithm, result);
            }

            Message::ToggleValidate(on) => self.validate = on,

            Message::ChooseImage => return self.choose_image(),

            Message::FilePicked(url) => {
                self.file_picked(url);
            }

            Message::FileDropped(path) => {
                self.dragging = false;
                self.load_file(path);
            }

            Message::FileTransfer(key) => {
                self.dragging = false;

                return Some(cosmic::command::file_transfer_receive(key).map(|result| {
                    cosmic::Action::App(match result.map(|paths| paths.into_iter().next()) {
                        Ok(Some(path)) => Message::FileDropped(path.into()),
                        Ok(None) => Message::DropFailed,
                        Err(why) => {
                            eprintln!("failed to receive the dropped file: {why}");
                            Message::DropFailed
                        }
                    })
                }));
            }

            Message::DropFailed => {
                self.dragging = false;
                self.error = Some(fl!("could-not-read-dropped-file"));
            }

            Message::DragEntered => {
                self.dragging = true;
            }

            Message::DragLeft => {
                self.dragging = false;
            }

            Message::PickCancelled => {}

            Message::PickFailed => {}
        }

        None
    }

    fn check_hash(&mut self) -> Option<Task<cosmic::Action<Message>>> {
        let path = self.image.path.clone()?;

        let algorithm = self.selected_hash;

        if algorithm == 0 {
            return None;
        }

        if let Some(checksum) = self.checksums.get(&algorithm).cloned() {
            self.show_checksum(checksum);
            return None;
        }

        self.hash_result = Some(HashResult::Checking);

        let task = cosmic::task::future(async move {
            let result = calculate_hash(&path, algorithm).await.map_err(|error| error.to_string());

            Message::HashCalculated { path, algorithm, result }
        })
        .map(cosmic::Action::App);

        Some(task)
    }

    fn hash_calculated(&mut self, path: PathBuf, algorithm: usize, result: Result<String, String>) {
        if self.image.path.as_ref() != Some(&path) {
            return;
        }

        match result {
            Ok(checksum) => {
                self.checksums.insert(algorithm, checksum.clone());

                if algorithm == self.selected_hash {
                    self.show_checksum(checksum);
                }
            }

            Err(error) => {
                eprintln!("hash calculation failed: {error}");
                self.error = Some(error);
                self.hash_result = Some(HashResult::Error);
            }
        }
    }

    fn show_checksum(&mut self, checksum: String) {
        let expected = self.hash_input.trim();

        if expected.is_empty() {
            self.hash_input = checksum;
            self.hash_result = None;
        } else {
            self.hash_result = Some(if checksum.eq_ignore_ascii_case(expected) {
                HashResult::Match
            } else {
                HashResult::Mismatch
            });
        }
    }

    fn choose_image(&self) -> Option<Task<cosmic::Action<Message>>> {
        let task = cosmic::task::future(async {
            let dialog = file_chooser::open::Dialog::new().title(fl!("choose-file")).filter(
                FileFilter::new(&fl!("disk-images")).glob("*.[Ii][Ss][Oo]").glob("*.[Ii][Mm][Gg]"),
            );

            match dialog.open_file().await {
                Ok(response) => Message::FilePicked(response.url().to_owned()),

                Err(file_chooser::Error::Cancelled) => Message::PickCancelled,

                Err(why) => {
                    eprintln!("{why:?}");
                    Message::PickFailed
                }
            }
        })
        .map(cosmic::Action::App);

        Some(task)
    }

    fn file_picked(&mut self, url: Url) {
        let Some(path) = url.to_file_path().ok() else {
            eprintln!("picked URI is not a local file: {url:?}");
            return;
        };

        self.load_file(path);
    }

    fn load_file(&mut self, path: PathBuf) {
        if path.is_dir() {
            self.error = Some(fl!("cannot-select-directories"));
            return;
        }

        let size = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.len(),

            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };

        self.set_image(&path, size, None);
    }

    fn set_image(&mut self, path: &PathBuf, size: u64, warning: Option<String>) {
        self.hash_result = None;
        self.error = None;

        if let Some(warning) = warning {
            self.error = Some(warning);
            return;
        }

        match File::open(path) {
            Ok(file) => {
                if is_windows_iso(&file) {
                    self.error = Some(fl!("win-isos-not-supported"));
                    return;
                }

                self.image.file.replace(file);
            }

            Err(_) => {
                self.error = Some(fl!("iso-open-failed"));
                return;
            }
        }

        self.checksums.clear();
        self.image.size = size;
        self.image.path = Some(path.clone());
    }
}

async fn calculate_hash(path: &Path, algorithm: usize) -> std::io::Result<String> {
    match algorithm {
        1 => hasher::<Sha512>(path).await,
        2 => hasher::<Sha256>(path).await,
        3 => hasher::<Sha1>(path).await,
        4 => hasher::<Md5>(path).await,
        5 => hasher::<Blake2b512>(path).await,

        _ => {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "No hash algorithm selected"))
        }
    }
}

fn is_windows_iso(file: &File) -> bool {
    let mut sector = [0; 2048];
    let mut offset = 16 * 2048;

    while file.read_exact_at(&mut sector, offset).is_ok() && sector[1..7] == *b"CD001\x01" {
        match sector[0] {
            1 => return sector[318..446].trim_ascii_end() == b"MICROSOFT CORPORATION",
            255 => break,
            _ => offset += 2048,
        }
    }

    false
}
