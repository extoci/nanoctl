//! Pictures on the clipboard, for the `advanced-clipboard` Lab.
//!
//! They are too large for the session's control messages. The host only announces a new one, and
//! the viewer's helper program moves it over HTTP with the same permissions as the session.
use std::{io::Cursor, sync::Mutex, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use sha2::{Digest, Sha256};

/// Compressed. Larger than a busy 8K screenshot.
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_PIXELS: u64 = 64_000_000;
pub const PATH: &str = "/v1/clipboard/image";

pub struct Image {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

/// A picture as it travels. The id only depends on its pixels.
#[derive(Clone)]
pub struct Packed {
    pub id: String,
    pub png: Bytes,
}

impl Image {
    pub fn read(clipboard: &mut arboard::Clipboard) -> Option<Self> {
        let image = clipboard.get_image().ok()?;
        (image.width > 0 && image.height > 0).then(|| Self {
            width: image.width,
            height: image.height,
            rgba: image.bytes.into_owned(),
        })
    }

    pub fn write(&self, clipboard: &mut arboard::Clipboard) -> Result<()> {
        // Another program can hold the clipboard for a moment.
        for attempt in 1.. {
            let image = arboard::ImageData {
                width: self.width,
                height: self.height,
                bytes: self.rgba.as_slice().into(),
            };
            match clipboard.set_image(image) {
                Ok(()) => break,
                Err(error) if attempt == 5 => return Err(error.into()),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        Ok(())
    }

    pub fn id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update((self.width as u64).to_le_bytes());
        hash.update(&self.rgba);
        let hash = hash.finalize();
        hash[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn pack(&self) -> Result<Packed> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, self.width as u32, self.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.write_header()?.write_image_data(&self.rgba)?;
        ensure!(png.len() <= MAX_BYTES, "the picture is too large");
        Ok(Packed {
            id: self.id(),
            png: png.into(),
        })
    }

    pub fn unpack(png: &[u8]) -> Result<Self> {
        let mut decoder = png::Decoder::new(Cursor::new(png));
        decoder.set_transformations(
            png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
        );
        let mut reader = decoder.read_info()?;
        let info = reader.info();
        let (width, height) = (info.width, info.height);
        ensure!(
            u64::from(width) * u64::from(height) <= MAX_PIXELS,
            "the picture is too large"
        );
        ensure!(
            reader.output_color_type() == (png::ColorType::Rgba, png::BitDepth::Eight),
            "unexpected picture format"
        );
        let mut rgba = vec![0; width as usize * height as usize * 4];
        reader.next_frame(&mut rgba)?;
        Ok(Self {
            width: width as usize,
            height: height as usize,
            rgba,
        })
    }
}

/// What the host offers to viewers: the last picture copied here or sent here.
static OFFER: Mutex<Option<Packed>> = Mutex::new(None);

pub fn offer(image: Option<Packed>) {
    *OFFER.lock().unwrap_or_else(|e| e.into_inner()) = image;
}

pub fn offered() -> Option<Packed> {
    OFFER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn announce(id: &str) -> String {
    serde_json::json!({"type": "clipboard-image", "id": id}).to_string()
}

/// Goes up with every copy, so an unchanged picture is never read again.
pub fn changes() -> u64 {
    #[cfg(windows)]
    // SAFETY: takes no arguments and only reads a counter.
    return unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }
        .into();
    #[cfg(target_os = "macos")]
    {
        use objc2::{class, msg_send, rc::Retained, runtime::NSObject};
        // SAFETY: arboard links AppKit. Both selectors exist on every macOS and take no arguments.
        let count: isize = unsafe {
            let board: Retained<NSObject> = msg_send![class!(NSPasteboard), generalPasteboard];
            msg_send![&*board, changeCount]
        };
        count as u64
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        0
    }
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?)
}

fn tag(answer: &reqwest::Response) -> Option<&str> {
    answer.headers().get("etag")?.to_str().ok()
}

/// Sends the picture on this computer's clipboard, unless the other computer has it already.
pub async fn push(base: &str) -> Result<()> {
    let image = Image::read(&mut arboard::Clipboard::new()?).context("no picture copied")?;
    let client = client()?;
    let url = format!("{base}{PATH}");
    let there = client.head(&url).send().await?;
    if there.status().is_success() && tag(&there) == Some(&format!("\"{}\"", image.id())) {
        return Ok(());
    }
    let body = tokio::task::spawn_blocking(move || image.pack()).await??;
    client
        .put(url)
        .body(body.png)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Puts the picture that the other computer offers on this computer's clipboard.
pub async fn pull(base: &str) -> Result<()> {
    let mut answer = client()?
        .get(format!("{base}{PATH}"))
        .send()
        .await?
        .error_for_status()?;
    let mut png = Vec::new();
    while let Some(part) = answer.chunk().await? {
        if png.len() + part.len() > MAX_BYTES {
            bail!("the picture is too large");
        }
        png.extend_from_slice(&part);
    }
    let image = tokio::task::spawn_blocking(move || Image::unpack(&png)).await??;
    image.write(&mut arboard::Clipboard::new()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_survives_the_trip_and_keeps_its_id() {
        let image = Image {
            width: 3,
            height: 2,
            rgba: (0..24).collect(),
        };
        let packed = image.pack().unwrap();
        let back = Image::unpack(&packed.png).unwrap();
        assert_eq!((back.width, back.height, &back.rgba), (3, 2, &image.rgba));
        assert_eq!(back.id(), packed.id);
        let tall = Image {
            width: 2,
            height: 3,
            ..back
        };
        assert_ne!(tall.id(), packed.id, "same pixels, other shape");
    }

    #[test]
    fn a_huge_or_broken_picture_is_refused_before_it_takes_memory() {
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 60_000, 60_000)
            .write_header()
            .unwrap()
            .write_chunk(png::chunk::IDAT, &[])
            .unwrap();
        let refused = Image::unpack(&png).err().unwrap();
        assert!(refused.to_string().contains("too large"), "{refused:#}");
        assert!(Image::unpack(b"not a picture").is_err());
    }
}
