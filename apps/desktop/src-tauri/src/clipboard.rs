use arboard::{Clipboard as SystemClipboard, Error};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// Another app has the clipboard open. It passes on its own, so it is worth
/// another try.
pub(crate) const OCCUPIED: &str = "Another application is using the clipboard.";
pub(crate) const UNAVAILABLE: &str = "The system clipboard is unavailable.";

/// A read gives up quickly: whoever needs the copy asks again.
const READ_RETRIES_MS: &[u64] = &[15, 30, 60];
/// A write is the last step of a transfer that would otherwise start over, so
/// it waits about a second for the app that has the clipboard open.
const WRITE_RETRIES_MS: &[u64] = &[15, 30, 60, 120, 240, 480];

/// What became of a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Written {
    /// The content is on the clipboard, with the change counter that belongs
    /// to it where the platform has one.
    Done(Option<u64>),
    /// The clipboard holds a newer copy, which stays.
    KeptNewer,
}

#[derive(Clone, PartialEq)]
pub(crate) enum Content {
    Text(String),
    Files(Vec<std::path::PathBuf>),
    Image {
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    },
}

pub(crate) enum Clipboard {
    // Keeping the handle alive also keeps copied text available to Linux clipboard clients.
    Native(Arc<Mutex<Option<SystemClipboard>>>),
    #[cfg(test)]
    Memory(Mutex<Memory>),
}

/// A test clipboard. It holds every format currently offered, like a native
/// clipboard holding text and a picture.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Memory {
    formats: Vec<Content>,
    /// Counts changes like the system clipboard's sequence number.
    changes: u64,
    /// Counts reads, so tests can prove that a read was skipped.
    reads: usize,
    /// How many of the next reads and writes find the clipboard open elsewhere.
    occupied: usize,
    /// The next read moves the counter, see `read_with_counters`.
    on_demand: bool,
    when_free: Option<Box<dyn FnOnce() + Send>>,
}

impl Clipboard {
    pub(crate) fn native() -> Self {
        Self::Native(Arc::new(Mutex::new(None)))
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self::Memory(Mutex::new(Memory::default()))
    }

    /// Offers several formats at once, as apps such as spreadsheets do.
    #[cfg(test)]
    pub(crate) fn offer(&self, formats: Vec<Content>) {
        if let Self::Memory(memory) = self {
            let mut memory = memory.lock().unwrap();
            memory.formats = formats;
            memory.changes += 1;
            memory.on_demand = false;
        }
    }

    /// Adds the formats without moving the counter, as macOS does.
    #[cfg(test)]
    pub(crate) fn fill(&self, formats: Vec<Content>) {
        if let Self::Memory(memory) = self {
            memory.lock().unwrap().formats = formats;
        }
    }

    /// Offers formats that the app renders when they are read.
    #[cfg(test)]
    pub(crate) fn offer_on_demand(&self, formats: Vec<Content>) {
        self.offer(formats);
        if let Self::Memory(memory) = self {
            memory.lock().unwrap().on_demand = true;
        }
    }

    /// The first format, without counting as a read.
    #[cfg(test)]
    pub(crate) fn peek(&self) -> Option<Content> {
        match self {
            Self::Memory(memory) => memory.lock().unwrap().formats.first().cloned(),
            Self::Native(_) => None,
        }
    }

    /// Runs `then` once the app that has the clipboard open lets go.
    #[cfg(test)]
    pub(crate) fn when_free(&self, then: impl FnOnce() + Send + 'static) {
        if let Self::Memory(memory) = self {
            memory.lock().unwrap().when_free = Some(Box::new(then));
        }
    }

    /// Makes the next `times` reads and writes fail as if another app had the
    /// clipboard open.
    #[cfg(test)]
    pub(crate) fn occupy(&self, times: usize) {
        if let Self::Memory(memory) = self {
            memory.lock().unwrap().occupied = times;
        }
    }

    /// How often the test clipboard was read.
    #[cfg(test)]
    pub(crate) fn reads(&self) -> usize {
        match self {
            Self::Memory(memory) => memory.lock().unwrap().reads,
            Self::Native(_) => 0,
        }
    }

    /// The system's clipboard change counter, where the platform has one. It
    /// moves whenever any app, TrapLink included, changes the clipboard.
    pub(crate) fn sequence(&self) -> Option<u64> {
        match self {
            Self::Native(_) => native_sequence(),
            #[cfg(test)]
            Self::Memory(memory) => memory.lock().ok().map(|memory| memory.changes),
        }
    }

    /// Whether the clipboard holds nothing at all, as after a password manager
    /// cleared it. A copy cannot be lost by replacing that.
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Native(_) => native_is_empty(),
            #[cfg(test)]
            Self::Memory(memory) => memory.lock().is_ok_and(|memory| memory.formats.is_empty()),
        }
    }

    /// `read_with_counters` without the counters.
    #[cfg(test)]
    pub(crate) async fn read(
        &self,
        rich: bool,
        text_limit: usize,
    ) -> Result<Option<Content>, String> {
        self.read_with_counters(rich, text_limit)
            .await
            .map(|(content, _)| content)
    }

    /// Reads the one format TrapLink will send, plus the change counter from
    /// before and after. `rich` peers accept files and images, and
    /// `text_limit` is the longest text they accept. The counter moves when
    /// an app copies in between, but also when the app that copied renders the
    /// format only now, as Office does.
    pub(crate) async fn read_with_counters(
        &self,
        rich: bool,
        text_limit: usize,
    ) -> Result<(Option<Content>, Option<(u64, u64)>), String> {
        match self {
            Self::Native(handle) => {
                access_native(handle.clone(), READ_RETRIES_MS, move |clipboard| {
                    let before = native_sequence();
                    let content = read_native(clipboard, rich, text_limit)?;
                    Ok((content, before.zip(native_sequence())))
                })
                .await
            }
            #[cfg(test)]
            Self::Memory(memory) => {
                let mut memory = memory.lock().map_err(|_| "Clipboard unavailable.")?;
                memory.reads += 1;
                memory.pass()?;
                let before = memory.changes;
                memory.changes += u64::from(std::mem::take(&mut memory.on_demand));
                let counters = Some((before, memory.changes));
                let formats = &memory.formats;
                if let Some(files) = formats.iter().find(|c| matches!(c, Content::Files(_))) {
                    return Ok((Some(files.clone()), counters));
                }
                let text = formats.iter().find_map(|c| match c {
                    Content::Text(text) if !text.is_empty() => Some(text.clone()),
                    _ => None,
                });
                choose(Ok(text), rich, text_limit, || {
                    Ok(formats
                        .iter()
                        .find(|c| matches!(c, Content::Image { .. }))
                        .cloned())
                })
                .map(|content| (content, counters))
                .map_err(|_| "Clipboard unavailable.".into())
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn write(&self, content: Content) -> Result<(), String> {
        self.write_unless(content, |_| Ok(false)).await.map(|_| ())
    }

    /// Replaces the clipboard unless `newer` says that it took a newer copy.
    /// `newer` gets the change counter just before every attempt: an app that
    /// holds the clipboard open is often putting that newer copy there. It can
    /// also refuse, as the permission may be gone by the time the app lets go.
    pub(crate) async fn write_unless(
        &self,
        content: Content,
        newer: impl Fn(Option<u64>) -> Result<bool, String> + Send + 'static,
    ) -> Result<Written, String> {
        if matches!(&content, Content::Text(text) if text.is_empty()) {
            return Ok(Written::Done(self.sequence()));
        }
        match self {
            Self::Native(handle) => {
                // Set once an attempt emptied the clipboard and then failed.
                let mut emptied = None;
                access_native(handle.clone(), WRITE_RETRIES_MS, move |clipboard| {
                    let now = native_sequence();
                    let cleared_here = emptied.is_some() && emptied == now;
                    match newer(now) {
                        Err(refusal) => return Ok(Err(refusal)),
                        Ok(true) if !cleared_here && !native_is_empty() => {
                            return Ok(Ok(Written::KeptNewer));
                        }
                        Ok(_) => {}
                    }
                    match &content {
                        Content::Text(text) => clipboard.set_text(text.as_str()),
                        Content::Files(paths) => {
                            // On Windows, arboard only adds the files to what
                            // is there. Apps that take text would go on
                            // pasting the old text.
                            clipboard.clear()?;
                            emptied = native_sequence();
                            clipboard.set().file_list(paths)
                        }
                        Content::Image {
                            width,
                            height,
                            rgba,
                        } => clipboard.set_image(arboard::ImageData {
                            width: *width,
                            height: *height,
                            bytes: rgba.as_slice().into(),
                        }),
                    }?;
                    Ok(Ok(Written::Done(native_sequence())))
                })
                .await?
            }
            #[cfg(test)]
            Self::Memory(memory) => {
                let mut memory = memory.lock().map_err(|_| "Clipboard unavailable.")?;
                memory.pass()?;
                if newer(Some(memory.changes))? && !memory.formats.is_empty() {
                    return Ok(Written::KeptNewer);
                }
                memory.formats = vec![content];
                memory.changes += 1;
                memory.on_demand = false;
                Ok(Written::Done(Some(memory.changes)))
            }
        }
    }
}

#[cfg(test)]
impl Memory {
    fn pass(&mut self) -> Result<(), String> {
        if self.occupied > 0 {
            self.occupied -= 1;
            return Err(OCCUPIED.into());
        }
        if let Some(then) = self.when_free.take() {
            then();
        }
        Ok(())
    }
}

fn read_native(
    clipboard: &mut SystemClipboard,
    rich: bool,
    text_limit: usize,
) -> Result<Option<Content>, Error> {
    match clipboard.get().file_list() {
        Ok(paths) if !paths.is_empty() => return Ok(Some(Content::Files(paths))),
        Ok(_) | Err(Error::ContentNotAvailable) => {}
        Err(error) => return Err(error),
    }
    let text = optional_text(clipboard.get_text());
    choose(text, rich, text_limit, || match clipboard.get_image() {
        Ok(image) => Ok(Some(Content::Image {
            width: image.width,
            height: image.height,
            rgba: image.bytes.into_owned(),
        })),
        Err(Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error),
    })
}

#[cfg(windows)]
fn native_sequence() -> Option<u64> {
    // Zero means this process has no access to the clipboard's window station.
    let sequence =
        unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
    (sequence != 0).then_some(u64::from(sequence))
}
#[cfg(target_os = "macos")]
fn native_sequence() -> Option<u64> {
    use objc2_app_kit::NSPasteboard;
    u64::try_from(NSPasteboard::generalPasteboard().changeCount()).ok()
}
#[cfg(not(any(windows, target_os = "macos")))]
fn native_sequence() -> Option<u64> {
    None
}
#[cfg(windows)]
fn native_is_empty() -> bool {
    unsafe { windows_sys::Win32::System::DataExchange::CountClipboardFormats() == 0 }
}
#[cfg(target_os = "macos")]
fn native_is_empty() -> bool {
    use objc2_app_kit::NSPasteboard;
    NSPasteboard::generalPasteboard()
        .types()
        .is_none_or(|types| types.is_empty())
}
#[cfg(not(any(windows, target_os = "macos")))]
fn native_is_empty() -> bool {
    false
}

/// Compresses a copied picture for a peer. Fast PNG keeps screenshots at a
/// fraction of their RGBA size without holding up the switch.
pub(crate) fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let failed = |_| "The copied picture could not be compressed.".to_string();
    let size = |n: usize| u32::try_from(n).map_err(|_| "The copied picture is too large.");
    let mut png = Vec::with_capacity(rgba.len() / 8);
    let mut encoder = png::Encoder::new(&mut png, size(width)?, size(height)?);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(failed)?;
    writer.write_image_data(rgba).map_err(failed)?;
    writer.finish().map_err(failed)?;
    Ok(png)
}

/// Decodes a PNG from a peer into RGBA. Its header must match the size the
/// peer declared, and the decoder may not allocate much beyond that picture.
pub(crate) fn decode_png(png: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
    let invalid = || "The received picture is invalid.".to_string();
    let rgba_len = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n > 0)
        .ok_or_else(invalid)?;
    let limits = png::Limits {
        bytes: rgba_len.saturating_add(1 << 20),
    };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), limits);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|_| invalid())?;
    let (w, h) = reader.info().size();
    if usize::try_from(w) != Ok(width) || usize::try_from(h) != Ok(height) {
        return Err(invalid());
    }
    let size = reader
        .output_buffer_size()
        .filter(|n| *n <= rgba_len)
        .ok_or_else(invalid)?;
    let mut pixels = vec![0u8; size];
    let frame = reader.next_frame(&mut pixels).map_err(|_| invalid())?;
    if frame.width != w || frame.height != h || frame.bit_depth != png::BitDepth::Eight {
        return Err(invalid());
    }
    pixels.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err(invalid()),
    };
    if rgba.len() == rgba_len {
        Ok(rgba)
    } else {
        Err(invalid())
    }
}

/// Picks text over a picture of the same copy. Spreadsheets, documents and
/// slides offer both, and text is what most pastes expect. Text is also the
/// only format older peers accept. A picture is used when there is no text,
/// or when the text is too long for the peer.
fn choose(
    text: Result<Option<String>, Error>,
    rich: bool,
    text_limit: usize,
    image: impl FnOnce() -> Result<Option<Content>, Error>,
) -> Result<Option<Content>, Error> {
    let text = match text {
        Ok(Some(text)) if !rich || text.len() <= text_limit => {
            return Ok(Some(Content::Text(text)))
        }
        // The text is there, only not readable right now. Spreadsheets offer
        // a picture of the cells too, which is not what the user copied.
        Err(Error::ClipboardOccupied) => return Err(Error::ClipboardOccupied),
        text => text,
    };
    match image() {
        Ok(Some(image)) => Ok(Some(image)),
        Ok(None) => text.map(|text| text.map(Content::Text)),
        Err(error) => match text {
            Ok(Some(text)) => Ok(Some(Content::Text(text))),
            _ => Err(error),
        },
    }
}

fn optional_text(result: Result<String, Error>) -> Result<Option<String>, Error> {
    match result {
        Err(Error::ContentNotAvailable) => Ok(None),
        Ok(text) if text.is_empty() => Ok(None),
        other => other.map(Some),
    }
}

async fn access_native<T: Send + 'static>(
    handle: Arc<Mutex<Option<SystemClipboard>>>,
    retries_ms: &'static [u64],
    mut operation: impl FnMut(&mut SystemClipboard) -> Result<T, Error> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || {
        let mut slot = handle.lock().map_err(|_| "Clipboard unavailable.")?;
        retry_occupied(retries_ms, || {
            let clipboard = match slot.as_mut() {
                Some(clipboard) => clipboard,
                None => slot.insert(SystemClipboard::new()?),
            };
            operation(clipboard)
        })
        .map_err(|error| match error {
            Error::ClipboardOccupied => OCCUPIED,
            Error::ConversionFailure => "The clipboard text could not be converted.",
            _ => UNAVAILABLE,
        })
    })
    .await
    .map_err(|_| "Clipboard task failed.")?
    .map_err(str::to_owned)
}

fn retry_occupied<T>(
    retries_ms: &[u64],
    mut operation: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    for delay_ms in retries_ms {
        match operation() {
            Err(Error::ClipboardOccupied) => std::thread::sleep(Duration::from_millis(*delay_ms)),
            result => return result,
        }
    }
    operation()
}

/// A screenshot-like RGBA picture: flat panels, a gradient and some detail.
#[cfg(test)]
pub(crate) fn screenshot(width: usize, height: usize) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let pixel = if y < height / 8 {
                [32, 32, 40, 255]
            } else if x < width / 4 {
                [(y % 256) as u8, 90, 160, 255]
            } else if (x / 7 + y / 11) % 9 == 0 {
                [(x * 31 % 256) as u8, (y * 17 % 256) as u8, 7, 200]
            } else {
                [250, 250, 250, 255]
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_clipboards_are_isolated_and_empty_writes_preserve_text() {
        let source = Clipboard::in_memory();
        let destination = Clipboard::in_memory();
        let sample = "  Olá\n世界 🌍\r\n";
        source
            .write(Content::Text(sample.to_owned()))
            .await
            .unwrap();
        assert!(destination.read(true, usize::MAX).await.unwrap().is_none());
        source.write(Content::Text(String::new())).await.unwrap();
        assert!(
            matches!(source.read(true, usize::MAX).await.unwrap(), Some(Content::Text(text)) if text == sample)
        );
    }

    fn picture() -> Content {
        Content::Image {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }
    }

    fn pick(text: Option<&str>, rich: bool, image: Option<Content>) -> Option<Content> {
        choose(Ok(text.map(str::to_owned)), rich, 8, || Ok(image)).unwrap()
    }

    #[test]
    fn copied_text_wins_over_its_picture_and_older_peers_get_text() {
        for rich in [false, true] {
            assert!(
                matches!(pick(Some("cells"), rich, Some(picture())), Some(Content::Text(t)) if t == "cells")
            );
        }
        assert!(matches!(
            pick(None, true, Some(picture())),
            Some(Content::Image { .. })
        ));
        // An older peer cannot take a picture. Reading it still lets the
        // sender explain that both computers need an update.
        assert!(matches!(
            pick(None, false, Some(picture())),
            Some(Content::Image { .. })
        ));
        assert!(pick(None, true, None).is_none());
        // Text that is too long for a modern peer falls back to the picture.
        let long = "x".repeat(9);
        assert!(matches!(
            pick(Some(&long), true, Some(picture())),
            Some(Content::Image { .. })
        ));
        assert!(matches!(pick(Some(&long), true, None), Some(Content::Text(t)) if t == long));
        assert!(
            matches!(pick(Some(&long), false, Some(picture())), Some(Content::Text(t)) if t == long)
        );
        // A broken picture does not hide usable text, and vice versa.
        assert!(matches!(
            choose(Ok(Some(long.clone())), true, 8, || Err(
                Error::ConversionFailure
            )),
            Ok(Some(Content::Text(_)))
        ));
        assert!(matches!(
            choose(Err(Error::ConversionFailure), true, 8, || Ok(Some(
                picture()
            ))),
            Ok(Some(Content::Image { .. }))
        ));
        assert!(matches!(
            choose(Err(Error::ConversionFailure), true, 8, || Ok(None)),
            Err(Error::ConversionFailure)
        ));
    }

    #[tokio::test]
    async fn memory_clipboard_offers_text_and_picture_together() {
        let clipboard = Clipboard::in_memory();
        clipboard.offer(vec![picture(), Content::Text("A1".into())]);
        assert!(
            matches!(clipboard.read(false, 8).await.unwrap(), Some(Content::Text(t)) if t == "A1")
        );
        clipboard.write(picture()).await.unwrap();
        assert!(matches!(
            clipboard.read(true, 8).await.unwrap(),
            Some(Content::Image { .. })
        ));
    }

    #[test]
    fn empty_and_nontext_reads_have_no_payload() {
        assert_eq!(optional_text(Ok(String::new())).unwrap(), None);
        assert_eq!(
            optional_text(Err(Error::ContentNotAvailable)).unwrap(),
            None
        );
        assert_eq!(optional_text(Ok(" ".into())).unwrap().as_deref(), Some(" "));
        assert!(matches!(
            optional_text(Err(Error::ConversionFailure)),
            Err(Error::ConversionFailure)
        ));
    }

    #[test]
    fn pictures_round_trip_through_png_and_shrink() {
        let (width, height) = (640, 360);
        let rgba = screenshot(width, height);
        let png = encode_png(width, height, &rgba).unwrap();
        assert!(
            png.len() * 6 < rgba.len(),
            "{} of {}",
            png.len(),
            rgba.len()
        );
        assert_eq!(decode_png(&png, width, height).unwrap(), rgba);
        // Pixels with any alpha survive exactly.
        let odd: Vec<u8> = (0..3 * 2 * 4).map(|n| (n * 37 % 256) as u8).collect();
        assert_eq!(
            decode_png(&encode_png(3, 2, &odd).unwrap(), 3, 2).unwrap(),
            odd
        );
    }

    #[test]
    fn received_pngs_must_match_the_declared_size() {
        let png = encode_png(10, 10, &[7; 400]).unwrap();
        assert!(decode_png(&png, 100, 100).is_err());
        assert!(decode_png(&png, 10, 11).is_err());
        assert!(decode_png(&png, 0, 10).is_err());
        assert!(decode_png(&png, usize::MAX, 2).is_err());
        assert!(decode_png(&png[..png.len() / 2], 10, 10).is_err());
        assert!(decode_png(b"not a picture", 10, 10).is_err());
        assert!(encode_png(10, 10, &[0; 399]).is_err());
        // Another encoder's RGB or grayscale picture still becomes RGBA.
        let mut gray = Vec::new();
        let mut encoder = png::Encoder::new(&mut gray, 2, 1);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0, 200]).unwrap();
        writer.finish().unwrap();
        assert_eq!(
            decode_png(&gray, 2, 1).unwrap(),
            [0, 0, 0, 255, 200, 200, 200, 255]
        );
    }

    #[tokio::test]
    async fn the_test_clipboard_counts_changes_and_reads() {
        let clipboard = Clipboard::in_memory();
        assert_eq!(clipboard.sequence(), Some(0));
        clipboard.write(Content::Text("a".into())).await.unwrap();
        clipboard.offer(vec![picture()]);
        assert_eq!(clipboard.sequence(), Some(2));
        let (content, sequence) = clipboard.read_with_counters(true, 8).await.unwrap();
        assert!(matches!(content, Some(Content::Image { .. })));
        assert_eq!(sequence, Some((2, 2)));
        assert_eq!(clipboard.reads(), 1);
        // Writing nothing leaves the clipboard and its counter alone.
        clipboard.write(Content::Text(String::new())).await.unwrap();
        assert_eq!(clipboard.sequence(), Some(2));
    }

    /// Replaces the text on the system clipboard, so it runs only on request, in an
    /// interactive session: `cargo test native_clipboard_sequence -- --ignored`.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "replaces the system clipboard"]
    async fn native_clipboard_sequence_moves_with_each_write_and_matches_the_read() {
        let clipboard = Clipboard::native();
        let before = clipboard
            .sequence()
            .expect("an interactive session has a clipboard counter");
        let text = "TrapLink clipboard sequence test";
        clipboard.write(Content::Text(text.into())).await.unwrap();
        let after = clipboard.sequence().unwrap();
        assert!(after > before, "{before} -> {after}");
        let (content, sequence) = clipboard
            .read_with_counters(false, usize::MAX)
            .await
            .unwrap();
        assert!(matches!(content, Some(Content::Text(read)) if read == text));
        assert_eq!(sequence, Some((after, after)));

        // Files replace the text instead of joining it.
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("copied.txt");
        std::fs::write(&file, "copied").unwrap();
        let written = clipboard
            .write_unless(
                Content::Files(vec![file]),
                move |now| Ok(now != Some(after)),
            )
            .await
            .unwrap();
        assert_eq!(written, Written::Done(clipboard.sequence()));
        assert!(matches!(
            clipboard.read(true, usize::MAX).await.unwrap(),
            Some(Content::Files(paths)) if paths.len() == 1
        ));
        assert!(matches!(
            SystemClipboard::new().unwrap().get_text(),
            Err(Error::ContentNotAvailable)
        ));
        // A copy that is already here stays.
        let kept = clipboard
            .write_unless(Content::Text("older".into()), |_| Ok(true))
            .await
            .unwrap();
        assert_eq!(kept, Written::KeptNewer);
    }

    /// Another program keeps the clipboard open for a few tenths of a second.
    /// Run it like the test above.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "replaces the system clipboard"]
    async fn native_clipboard_write_outlasts_a_program_that_holds_it() {
        use windows_sys::Win32::System::DataExchange::{CloseClipboard, OpenClipboard};
        let clipboard = Clipboard::native();
        clipboard
            .write(Content::Text("before".into()))
            .await
            .unwrap();
        let (opened, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || unsafe {
            // A window owner makes this a different opener than the write.
            let window = windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow();
            assert_ne!(OpenClipboard(window), 0);
            opened.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            CloseClipboard();
        });
        wait.recv().unwrap();
        clipboard
            .write(Content::Text("after".into()))
            .await
            .unwrap();
        holder.join().unwrap();
        assert!(matches!(
            clipboard.read(true, usize::MAX).await.unwrap(),
            Some(Content::Text(text)) if text == "after"
        ));
    }

    #[test]
    fn occupied_clipboard_retries_then_recovers() {
        let mut attempts = 0;
        let result = retry_occupied(READ_RETRIES_MS, || {
            attempts += 1;
            if attempts == 1 {
                Err(Error::ClipboardOccupied)
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok());
        assert_eq!(attempts, 2);
    }

    /// Each format is read by opening the clipboard again, so another app can
    /// get in between.
    #[test]
    fn text_that_is_occupied_for_a_moment_is_not_replaced_by_its_picture() {
        let mut attempts = 0;
        let content = retry_occupied(READ_RETRIES_MS, || {
            attempts += 1;
            let text = match attempts {
                1 => Err(Error::ClipboardOccupied),
                _ => Ok("cells".to_string()),
            };
            choose(optional_text(text), true, usize::MAX, || {
                Ok(Some(picture()))
            })
        });
        assert!(matches!(content, Ok(Some(Content::Text(text))) if text == "cells"));
    }

    #[test]
    fn contention_has_a_bound_and_permanent_errors_return_immediately() {
        let mut attempts = 0;
        let result = retry_occupied::<()>(READ_RETRIES_MS, || {
            attempts += 1;
            Err(Error::ClipboardOccupied)
        });
        assert!(matches!(result, Err(Error::ClipboardOccupied)));
        assert_eq!(attempts, 4);

        let mut attempts = 0;
        let result = retry_occupied::<()>(READ_RETRIES_MS, || {
            attempts += 1;
            Err(Error::ClipboardNotSupported)
        });
        assert!(matches!(result, Err(Error::ClipboardNotSupported)));
        assert_eq!(attempts, 1);
    }
}
