use super::{App, Notice};
use crate::input::media::{self, ClipboardContent};
use celeste_core::Attachment;
use celeste_media::image;
use tokio::task::{JoinHandle, spawn_blocking};

const LOADING: &str = "Preparing attachment…";
const TOO_LARGE: &str = "Attachments exceed the 8 MiB message limit";

type Prepared = Result<Paste, String>;
pub(crate) type Load = JoinHandle<Prepared>;

pub(crate) enum Paste {
    Images(Vec<Attachment>),
    Text(String),
}

fn clipboard(budget: usize) -> Prepared {
    match media::read_clipboard().ok_or("Clipboard has no image or text")? {
        ClipboardContent::Text(text) => Ok(Paste::Text(text)),
        ClipboardContent::Image(image) => {
            let width = image
                .width
                .try_into()
                .map_err(|_| "Invalid clipboard width")?;
            let height = image
                .height
                .try_into()
                .map_err(|_| "Invalid clipboard height")?;
            let file = image::from_rgba("clipboard.png", width, height, image.bytes.into_owned())
                .map_err(|e| e.to_string())?;
            if file.data.len() > budget {
                return Err(TOO_LARGE.into());
            }
            Ok(Paste::Images(vec![file]))
        }
    }
}

impl App {
    pub(super) fn load_paste(&mut self, text: Option<String>) {
        let used = self.input.attachments().map(|file| file.data.len()).sum();
        let mut budget = celeste_protocol::MAX_INPUT.saturating_sub(used);
        let job = if let Some(text) = text {
            // Never interpret a path pasted into /title, etc. as a drop.
            let drops = self
                .input
                .command(self.commands())
                .is_none_or(|inv| matches!(inv.command.name, "queue" | "steer"));
            if !drops {
                self.input.paste(text);
                return;
            }
            let paths = self.input.composer_paste(text);
            if paths.is_empty() {
                return;
            }
            spawn_blocking(move || {
                let mut images = Vec::new();
                for path in paths {
                    let image = image::open(path).map_err(|e| e.to_string())?;
                    budget = budget.checked_sub(image.data.len()).ok_or(TOO_LARGE)?;
                    images.push(image);
                }
                Ok(Paste::Images(images))
            })
        } else {
            spawn_blocking(move || clipboard(budget))
        };
        self.note(LOADING);
        self.loading = Some(job);
    }

    pub(crate) fn finish_load(&mut self, result: Result<Prepared, tokio::task::JoinError>) {
        self.loading = None;
        if matches!(&self.notice, Some(Notice::Note(text)) if text == LOADING) {
            self.notice = None;
        }
        match result.unwrap_or_else(|err| Err(err.to_string())) {
            Err(err) => self.error(err),
            Ok(Paste::Text(text)) => self.input.paste(text),
            Ok(Paste::Images(images)) => {
                for image in images {
                    self.input.insert_attachment(image);
                }
            }
        }
    }
}
