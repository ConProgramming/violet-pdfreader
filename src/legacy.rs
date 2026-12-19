// Read the earlier PDF Reader's bounded VPDF01 raster package after an app upgrade.
use flate2::{Decompress, FlushDecompress, Status};
use std::{fs::File, io::{Read, Seek, SeekFrom}, path::{Path, PathBuf}};
use violet::agent::Json;

const MAGIC: &[u8] = b"VPDF01\0\0";
const MAX_HEADER: usize = 128 * 1024;
const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_PAGES: usize = 500;
const LEGACY_WIDTH: u32 = 640;
const LEGACY_HEIGHT: u32 = 1070;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy)]
struct Frame {
    width: u32,
    height: u32,
    offset: u64,
    count: usize,
}

struct Page {
    fit: Frame,
    zoom: Frame,
}

pub struct LegacyDocument {
    path: PathBuf,
    payload_offset: u64,
    pages: Vec<Page>,
    title: String,
}

// The SDK JSON parser is recursive. Cap nesting before parsing attacker-controlled
// metadata, while respecting strings and escapes. The original schema needs depth 4.
pub fn bounded_json(bytes: &[u8]) -> Option<Json> {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for &byte in bytes {
        if quoted {
            if escaped { escaped = false; }
            else if byte == b'\\' { escaped = true; }
            else if byte == b'"' { quoted = false; }
        } else {
            match byte {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > 8 { return None; }
                }
                b'}' | b']' => depth = depth.checked_sub(1)?,
                _ => {}
            }
        }
    }
    if depth != 0 || quoted { return None; }
    Json::parse(std::str::from_utf8(bytes).ok()?)
}

pub fn integer(value: &Json, upper: u64) -> Option<u64> {
    let n = value.as_f64()?;
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 || n > upper as f64 {
        return None;
    }
    Some(n as u64)
}

impl Frame {
    fn parse(value: &Json, zoomed: bool, payload_size: u64) -> Option<Self> {
        let values = value.as_array()?;
        if values.len() != 4 { return None; }
        let factor = if zoomed { 2 } else { 1 };
        let width = integer(&values[0], (LEGACY_WIDTH * factor) as u64)? as u32;
        let height = integer(&values[1], (LEGACY_HEIGHT * factor) as u64)? as u32;
        let offset = integer(&values[2], payload_size)?;
        let count = integer(&values[3], (width as u64 * height as u64 * 4 + 4096).min(payload_size))? as usize;
        if width == 0 || height == 0 || count == 0 || offset.checked_add(count as u64)? > payload_size {
            return None;
        }
        Some(Self { width, height, offset, count })
    }
}

impl LegacyDocument {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        if size > MAX_FILE { return Err("Earlier document exceeds size limit".into()); }
        let mut magic = [0u8; 8];
        file.read_exact(&mut magic)?;
        if &magic != MAGIC { return Err("Unrecognized earlier document format".into()); }
        let mut header_size = [0u8; 4];
        file.read_exact(&mut header_size)?;
        let header_size = u32::from_le_bytes(header_size) as usize;
        if !(1..=MAX_HEADER).contains(&header_size) { return Err("Invalid earlier document header".into()); }
        let mut header = vec![0u8; header_size];
        file.read_exact(&mut header)?;
        let payload_offset = file.stream_position()?;
        let payload_size = size.checked_sub(payload_offset).ok_or("Incomplete earlier document")?;
        let metadata = bounded_json(&header).ok_or("Invalid earlier document metadata")?;
        let title = metadata.get("title").and_then(Json::as_str).unwrap_or("Document").chars().filter(|c| !c.is_control()).take(120).collect();
        let pages = metadata.get("pages").and_then(Json::as_array).ok_or("Invalid earlier document page table")?;
        if !(1..=MAX_PAGES).contains(&pages.len()) { return Err("Invalid earlier document page count".into()); }
        let mut parsed = Vec::with_capacity(pages.len());
        for page in pages {
            let fit = page.get("fit").and_then(|x| Frame::parse(x, false, payload_size)).ok_or("Invalid earlier fit image")?;
            let zoom = page.get("zoom").and_then(|x| Frame::parse(x, true, payload_size)).ok_or("Invalid earlier zoom image")?;
            parsed.push(Page { fit, zoom });
        }
        Ok(Self { path: path.to_path_buf(), payload_offset, pages: parsed, title })
    }

    pub fn page_count(&self) -> usize { self.pages.len() }

    pub fn title(&self) -> &str { &self.title }

    fn frame(&self, page: usize, zoomed: bool) -> Result<Frame> {
        let page = self.pages.get(page).ok_or("Earlier page out of bounds")?;
        Ok(if zoomed { page.zoom } else { page.fit })
    }

    pub fn dimensions(&self, page: usize, zoomed: bool, view: (u32, u32)) -> Result<(u32, u32)> {
        let fit = self.frame(page, false)?;
        let frame = self.frame(page, zoomed)?;
        let ratio = (view.0 as f64 / fit.width as f64).min(view.1 as f64 / fit.height as f64).min(1.0);
        Ok(((frame.width as f64 * ratio).round().max(1.0) as u32,
            (frame.height as f64 * ratio).round().max(1.0) as u32))
    }

    pub fn render(&self, page: usize, zoomed: bool, dims: (u32, u32), region: (u32, u32, u32, u32)) -> Result<Vec<u8>> {
        let frame = self.frame(page, zoomed)?;
        let (w, h) = dims;
        let (x, y, rw, rh) = region;
        if w == 0 || h == 0 || rw == 0 || rh == 0 || rw > 720 || rh > 1500
            || x.checked_add(rw).is_none_or(|end| end > w) || y.checked_add(rh).is_none_or(|end| end > h) {
            return Err("Invalid earlier image viewport".into());
        }
        let bytes = frame.width as usize * frame.height as usize * 4;
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.payload_offset + frame.offset))?;
        let mut compressed = vec![0u8; frame.count];
        file.read_exact(&mut compressed)?;
        let mut source = vec![0u8; bytes + 1];
        let mut decoder = Decompress::new(true);
        let status = decoder.decompress(&compressed, &mut source, FlushDecompress::Finish)?;
        if status != Status::StreamEnd || decoder.total_in() != frame.count as u64 || decoder.total_out() != bytes as u64 {
            return Err("Invalid earlier compressed image".into());
        }
        let mut pixels = vec![0u8; rw as usize * rh as usize * 4];
        for row in 0..rh {
            let sy = (u64::from(y + row) * u64::from(frame.height) / u64::from(h)) as usize;
            for col in 0..rw {
                let sx = (u64::from(x + col) * u64::from(frame.width) / u64::from(w)) as usize;
                let src = (sy * frame.width as usize + sx) * 4;
                let dest = (row as usize * rw as usize + col as usize) * 4;
                // The original Swift/PDFKit pack used little-endian premultiplied BGRA.
                // The native renderer and common presentation buffer use RGBA.
                pixels[dest..dest + 4].copy_from_slice(&[
                    source[src + 2], source[src + 1], source[src], source[src + 3],
                ]);
            }
        }
        Ok(pixels)
    }
}

#[cfg(test)]
pub(crate) fn synthetic_packet(invalid: bool) -> Vec<u8> {
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write;
    let mut writer = ZlibEncoder::new(Vec::new(), Compression::fast());
    writer.write_all(&[10, 20, 250, 255, 200, 30, 15, 255]).unwrap();
    let compressed = writer.finish().unwrap();
    let count = compressed.len();
    let metadata = format!("{{\"title\":\"Fixture\",\"pages\":[{{\"fit\":[2,1,0,{count}],\"zoom\":[2,1,0,{count}]}}]}}");
    let mut data = Vec::new();
    data.extend_from_slice(MAGIC);
    data.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
    data.extend_from_slice(metadata.as_bytes());
    data.extend_from_slice(&compressed);
    if invalid { *data.last_mut().unwrap() ^= 1; }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrated_raster_opens_and_crops() {
        let path = std::env::temp_dir().join(format!("pdfreader-legacy-{}.vpdf", std::process::id()));
        std::fs::write(&path, synthetic_packet(false)).unwrap();
        let doc = LegacyDocument::open(&path).unwrap();
        assert_eq!(doc.page_count(), 1);
        assert_eq!(doc.title(), "Fixture");
        let dims = doc.dimensions(0, false, (640, 1040)).unwrap();
        assert_eq!(dims, (2, 1));
        assert_eq!(doc.render(0, false, dims, (1, 0, 1, 1)).unwrap(), [15, 30, 200, 255]);
        std::fs::write(&path, synthetic_packet(true)).unwrap();
        assert!(LegacyDocument::open(&path).unwrap().render(0, false, dims, (0, 0, 2, 1)).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn hostile_metadata_is_bounded() {
        assert!(bounded_json(b"[[[[[[[[[0]]]]]]]]]").is_none());
        assert!(bounded_json(br#"{"title":"[not depth]", "pages":[]}"#).is_some());
        assert!(integer(&Json::Number(1.5), 500).is_none());
        assert!(integer(&Json::Number(-1.0), 500).is_none());
        let frame = Json::parse("[641,1,0,1]").unwrap();
        assert!(Frame::parse(&frame, false, 1).is_none());
        let frame = Json::parse("[1,1,10,10]").unwrap();
        assert!(Frame::parse(&frame, false, 12).is_none());
    }
}
