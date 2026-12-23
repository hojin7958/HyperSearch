//! File content is fetched only by the explicit Space command. No HTTP,
//! browser, application handlers, shell preview extensions or disk cache.
use std::{
    fs::File,
    io::Read,
    os::windows::fs::MetadataExt,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
const TEXT_BYTES: usize = 256 * 1024;
const IMAGE_SIDE: u32 = 1600;
pub(super) struct Image {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u8>,
}
pub(super) enum Content {
    Text(String),
    Image(Image),
    Info(String),
}
fn decode_text(mut bytes: &[u8], cut: bool) -> Option<String> {
    let utf16 = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        Some((&bytes[2..], bytes[0] == 0xff))
    } else if bytes.len().is_multiple_of(2) && bytes.contains(&0) {
        // BOM-less files need a consistent ASCII/whitespace lane to avoid
        // interpreting ordinary CP949 text or arbitrary binary as UTF-16.
        let mut zero = [0usize; 2];
        for pair in bytes.as_chunks::<2>().0.iter().take(512) {
            zero[0] += usize::from(pair[0] == 0 && pair[1].is_ascii());
            zero[1] += usize::from(pair[1] == 0 && pair[0].is_ascii());
        }
        (zero[0].max(zero[1]) >= 2 && zero[0].max(zero[1]) > zero[0].min(zero[1]) * 4)
            .then_some((bytes, zero[1] > zero[0]))
    } else {
        None
    };
    if let Some((data, le)) = utf16 {
        if !cut && !data.len().is_multiple_of(2) {
            return None;
        }
        let mut units = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect::<Vec<_>>();
        if cut && units.last().is_some_and(|v| (0xd800..=0xdbff).contains(v)) {
            units.pop();
        }
        if units.contains(&0) {
            return None;
        }
        return String::from_utf16(&units).ok();
    }
    bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => return Some(s.into()),
        Err(err) if cut && err.error_len().is_none() => {
            return std::str::from_utf8(&bytes[..err.valid_up_to()])
                .ok()
                .map(String::from);
        }
        _ => {}
    }
    use windows_sys::Win32::Globalization::{MB_ERR_INVALID_CHARS, MultiByteToWideChar};
    let mut out = vec![0u16; bytes.len()];
    for trim in 0..=usize::from(cut) {
        let n = unsafe {
            MultiByteToWideChar(
                949,
                MB_ERR_INVALID_CHARS,
                bytes.as_ptr(),
                (bytes.len() - trim) as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n > 0 {
            return String::from_utf16(&out[..n as usize]).ok();
        }
    }
    None
}
fn scaled(w: u32, h: u32) -> (u32, u32) {
    let edge = w.max(h).max(IMAGE_SIDE);
    let scale = |n: u32| ((n as u64 * IMAGE_SIDE as u64 / edge as u64) as u32).max(1);
    (scale(w), scale(h))
}
fn image(path: &str, cancel: &AtomicBool) -> Option<Image> {
    use windows::{
        Win32::{
            Foundation::GENERIC_READ,
            Graphics::Imaging::*,
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        },
        core::PCWSTR,
    };
    use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    unsafe {
        if CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) < 0 {
            return None;
        }
        let _guard = Guard;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide = super::wide(path);
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w as u64 * h as u64 > 128_000_000 || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let (width, height) = scaled(w, h);
        let source = if (w, h) == (width, height) {
            WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGR, &frame).ok()?
        } else {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&frame, width, height, WICBitmapInterpolationModeFant)
                .ok()?;
            WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGR, &scaler).ok()?
        };
        let stride = 4 * width;
        let mut pixels = vec![0; (stride * height) as usize];
        // Read bands to release the decoder promptly on dismissal.
        for y in (0..height).step_by(128) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let end = (y + 128).min(height);
            let area = WICRect {
                X: 0,
                Y: y as i32,
                Width: width as i32,
                Height: (end - y) as i32,
            };
            source
                .CopyPixels(
                    &area,
                    stride,
                    &mut pixels[(y * stride) as usize..(end * stride) as usize],
                )
                .ok()?;
        }
        Some(Image {
            width: width as i32,
            height: height as i32,
            pixels,
        })
    }
}
pub(super) fn load(path: &str, cancel: &AtomicBool) -> Content {
    let file = Path::new(path);
    let info = |msg: &str| Content::Info(msg.into());
    if cancel.load(Ordering::Acquire) {
        return info("");
    }
    let Ok(meta) = std::fs::metadata(file) else {
        return info("파일 정보를 읽을 수 없습니다. 경로와 권한을 확인하세요.");
    };
    if !meta.is_file() {
        return info("폴더입니다. Enter를 누르면 탐색기에서 열립니다.");
    }
    if meta.file_attributes() & (0x1000 | 0x40000 | 0x400000) != 0 {
        return info("온라인 전용 파일입니다. 열려면 Enter를 누르세요.");
    }
    let ext = file
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if cancel.load(Ordering::Relaxed) {
        return info("");
    }
    match ext.as_str() {
        "jpg" | "jpeg" | "bmp" | "png" | "gif" | "tiff" | "tif" | "ico" | "webp" | "heic"
        | "heif" | "avif" => image(path, cancel).map(Content::Image).unwrap_or_else(|| {
            info("이 사진을 표시할 수 없습니다. Enter로 기본 앱에서 열 수 있습니다.")
        }),
        "txt" | "log" | "md" | "csv" | "tsv" | "ini" | "yml" | "yaml" | "xml" | "html" | "css"
        | "json" | "toml" | "py" | "rs" | "js" | "ts" | "sql" | "ps1" | "c" | "cpp" | "h"
        | "java" | "go" | "cs" | "sh" | "bat" => {
            let mut data = Vec::with_capacity(meta.len().min(TEXT_BYTES as u64) as usize);
            let read =
                File::open(path).and_then(|f| f.take(TEXT_BYTES as u64).read_to_end(&mut data));
            if read.is_err() {
                return info("파일을 읽을 수 없습니다. 잠금 상태와 권한을 확인하세요.");
            }
            if cancel.load(Ordering::Acquire) {
                return info("");
            }
            let cut = meta.len() > data.len() as u64;
            if let Some(s) = decode_text(&data, cut) {
                let mut text = s.replace("\r\n", "\n").replace('\n', "\r\n");
                if cut {
                    text.push_str("\r\n\r\n… 처음 256 KiB까지 표시했습니다.")
                }
                if text.is_empty() {
                    return info("빈 텍스트 파일입니다.");
                }
                Content::Text(text)
            } else {
                info("텍스트 인코딩을 확인할 수 없습니다. Enter로 기본 앱에서 열 수 있습니다.")
            }
        }
        _ => info("파일 정보만 표시합니다. Enter를 누르면 기본 앱에서 열립니다."),
    }
}
// Create at most one decoder thread, and only on the first explicit preview.
// New selections coalesce while a codec finishes an uninterruptible call.
pub(super) struct Worker {
    queue: std::sync::mpsc::Sender<(String, std::sync::Arc<AtomicBool>)>,
    thread: std::thread::JoinHandle<()>,
}
impl Worker {
    pub(super) fn request(
        slot: &mut Option<Self>,
        path: String,
        cancel: std::sync::Arc<AtomicBool>,
        events: super::EventSender,
    ) -> Result<(), String> {
        if slot.as_ref().is_none_or(|w| w.thread.is_finished()) {
            let (queue, rx) = std::sync::mpsc::channel::<(String, std::sync::Arc<AtomicBool>)>();
            let thread = std::thread::Builder::new()
                .name("file-preview".into())
                .spawn(move || {
                    while let Ok(mut job) = rx.recv() {
                        while let Ok(next) = rx.try_recv() {
                            job = next;
                        }
                        let (path, cancel) = job;
                        if cancel.load(Ordering::Acquire) {
                            continue;
                        }
                        let item = load(&path, &cancel);
                        if !cancel.load(Ordering::Acquire) {
                            events.send(super::AppEvent::Preview(cancel, item));
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            *slot = Some(Self { queue, thread });
        }
        slot.as_ref()
            .unwrap()
            .queue
            .send((path, cancel))
            .map_err(|e| e.to_string())
    }
    pub(super) fn interrupt(&self) {
        use std::os::windows::io::AsRawHandle;
        // Only this worker's blocking file reads can be interrupted. Pure
        // decoding also checks the cancellation token between output strips.
        unsafe {
            windows_sys::Win32::System::IO::CancelSynchronousIo(self.thread.as_raw_handle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_decodes_and_bounds() {
        for bytes in [
            &[0xFF, 0xFE, 0x00, 0xAC][..],
            &[0xFE, 0xFF, 0xAC, 0x00],
            &[0xB0, 0xA1],
            "가".as_bytes(),
        ] {
            assert_eq!(decode_text(bytes, false).unwrap(), "가");
        }
        assert_eq!(decode_text(&[65, 0xe2, 0x82], true).unwrap(), "A");
        assert!(decode_text(&[65, 0, 66], false).is_none());
        assert_eq!(scaled(8000, 6000), (1600, 1200));
        assert_eq!(scaled(1, 2000), (1, 1600));
        assert_eq!(scaled(40, 60), (40, 60));
        for little in [true, false] {
            let sample = "문서 ABC\r\n한글";
            let data = sample
                .encode_utf16()
                .flat_map(|c| {
                    if little {
                        c.to_le_bytes()
                    } else {
                        c.to_be_bytes()
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(decode_text(&data, false).unwrap(), sample);
        }
        assert_eq!(
            decode_text(&[0xff, 0xfe, 65, 0, 0x3d, 0xd8], true).unwrap(),
            "A"
        );
        assert_eq!(decode_text(&[0xb0, 0xa1, 0xb0], true).unwrap(), "가");
        assert!(decode_text(&[0xff, 0xfe, 65], false).is_none());
    }
    #[test]
    fn text_read_limit_cancellation_and_info_only() {
        let path = std::env::temp_dir().join(format!(
            "hf-preview-{}-{}.txt",
            std::process::id(),
            crate::resident::now()
        ));
        let mut data = vec![b'a'; TEXT_BYTES - 2];
        data.extend_from_slice("끝숨은내용".as_bytes());
        std::fs::write(&path, data).unwrap();
        let cancel = AtomicBool::new(false);
        let Content::Text(text) = load(path.to_str().unwrap(), &cancel) else {
            panic!("expected text")
        };
        assert!(text.contains("256 KiB") && !text.contains("숨은내용"));
        assert!(text.starts_with(&"a".repeat(TEXT_BYTES - 2)));
        let other = path.with_extension("pdf");
        std::fs::rename(&path, &other).unwrap();
        assert!(
            matches!(load(other.to_str().unwrap(),&cancel),Content::Info(t) if t.contains("파일 정보만"))
        );
        cancel.store(true, Ordering::Release);
        assert!(matches!(load(other.to_str().unwrap(),&cancel),Content::Info(t) if t.is_empty()));
        std::fs::remove_file(other).unwrap();
    }
}
