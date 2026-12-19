mod legacy;
mod search;
use legacy::LegacyDocument;
use search::{LocatedMatch, SearchTask};
use reader_core::{CancelToken, Document, PixelRect, RenderRequest, SearchHit, SearchOptions, Size};
use std::{fs::File, io::Read, path::{Path, PathBuf}, sync::mpsc::TryRecvError, time::{Duration, Instant}};
use violet::{
    device, faceplate::{self as fp, parts, semantics::{publish, UiElement, UiTreeSnapshot}, Typography},
    keyboard::{self, Key, Keyboard}, store::Journal, rgb, Canvas, Fonts, Rect, Screen,
};

const APP: &str = "pdfreader";
const DEMO: &[u8] = include_bytes!("../fixtures/quarterly-brief.pdf");
const MAX_DOCUMENT: usize = 16 * 1024 * 1024;
const MAX_PAGES: usize = 500;
const MAX_PAGE_SIDE: f32 = 1_000_000.0;
const TEXT_INDEX_BUDGET: usize = 8 * 1024 * 1024;
const VIEW: Rect = Rect::new(32, 258, 688, 1298);
const SOURCE: Rect = Rect::new(32, 202, 452, 252);
const OPEN: Rect = Rect::new(468, 192, 688, 252);
const PAGE_LABEL: Rect = Rect::new(32, 1308, 216, 1354);
const SEARCH_LABEL: Rect = Rect::new(220, 1308, 476, 1354);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err("File size limit exceeded".into());
    }
    Ok(bytes)
}

fn open_pdf(bytes: Vec<u8>) -> Result<Document> {
    let doc = Document::from_bytes(bytes, None)?;
    if doc.page_count() == 0 || doc.page_count() > MAX_PAGES {
        return Err("Document must contain 1 to 500 pages".into());
    }
    doc.set_text_index_budget(TEXT_INDEX_BUDGET);
    Ok(doc)
}

enum SourceDocument {
    Native(Document),
    Earlier(LegacyDocument),
}

impl SourceDocument {
    fn page_count(&self) -> usize {
        match self {
            Self::Native(doc) => doc.page_count(),
            Self::Earlier(doc) => doc.page_count(),
        }
    }

    fn is_searchable(&self) -> bool { matches!(self, Self::Native(_)) }

    fn title(&self) -> String {
        let title = match self {
            Self::Native(doc) => doc.info().title.unwrap_or_default(),
            Self::Earlier(doc) => doc.title().to_owned(),
        };
        title.chars().filter(|c| !c.is_control()).take(120).collect()
    }
}

struct LoadedDocument {
    doc: SourceDocument,
    token: Option<String>,
}

fn data_dir() -> PathBuf {
    if std::env::var("VIOLET_FAKE").as_deref() == Ok("1") {
        if let Some(path) = std::env::var_os("VIOLET_FAKE_DATA") { return PathBuf::from(path); }
    }
    PathBuf::from("/data")
}

fn token_valid(token: &str) -> bool {
    matches!(token.len(), 6 | 16) && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn current_token(directory: &Path) -> Result<Option<String>> {
    let marker_path = directory.join("pdfreader.doc");
    let marker = match read_bounded(&marker_path, 40) {
        Ok(bytes) => bytes,
        Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    let token = std::str::from_utf8(&marker)?.trim();
    if !token_valid(token) { return Err("Invalid document marker".into()); }
    Ok(Some(token.to_owned()))
}

fn native_token(bytes: &[u8]) -> String {
    use ring::digest::{digest, SHA256};
    digest(&SHA256, bytes).as_ref()[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn load_current(directory: &Path) -> Result<Option<LoadedDocument>> {
    let Some(token) = current_token(directory)? else { return Ok(None) };
    let path = directory.join(format!("pdfreader.{token}"));
    let doc = if token.len() == 6 {
        SourceDocument::Earlier(LegacyDocument::open(&path)?)
    } else {
        let bytes = read_bounded(&path, MAX_DOCUMENT)?;
        if native_token(&bytes) != token { return Err("PDF content does not match its import marker".into()); }
        SourceDocument::Native(open_pdf(bytes)?)
    };
    Ok(Some(LoadedDocument { doc, token: Some(token) }))
}

fn sample() -> Result<LoadedDocument> {
    Ok(LoadedDocument { doc: SourceDocument::Native(open_pdf(DEMO.to_vec())?), token: None })
}

fn previous_token(journal: &mut Journal, directory: &Path) -> Option<String> {
    let saved = journal.load_str("");
    if let Some((token, _)) = saved.split_once(':') {
        if token_valid(token) { return Some(token.to_owned()); }
    }
    let bytes = read_bounded(&directory.join("pdfreader.page"), 512).ok()?;
    let value = legacy::bounded_json(&bytes)?;
    let token = value.get("token")?.as_str()?;
    (token.len() == 6 && token_valid(token)).then(|| token.to_owned())
}

fn retire_previous(directory: &Path, previous: Option<&str>, current: &str) {
    if let Some(old) = previous.filter(|old| *old != current && token_valid(old)) {
        // Never retire a packet if another import has changed the committed pointer.
        if current_token(directory).ok().flatten().as_deref() == Some(current) {
            let _ = std::fs::remove_file(directory.join(format!("pdfreader.{old}")));
        }
    }
}

fn restore_position(journal: &mut Journal, directory: &Path, loaded: &LoadedDocument) -> usize {
    let Some(token) = &loaded.token else { return 0 };
    let max_page = loaded.doc.page_count().saturating_sub(1);
    let saved = journal.load_str("");
    if let Some((saved_token, page)) = saved.split_once(':') {
        if saved_token == token {
            return page.parse::<usize>().ok().filter(|&p| p <= max_page).unwrap_or(0);
        }
    }
    previous_position(directory, token, max_page).unwrap_or(0)
}

fn previous_position(directory: &Path, token: &str, max_page: usize) -> Option<usize> {
    // Preserve the previous Python app's reading position on the first native launch.
    if token.len() != 6 { return None; }
    let bytes = read_bounded(&directory.join("pdfreader.page"), 512).ok()?;
    let state = legacy::bounded_json(&bytes)?;
    if state.get("token")?.as_str()? != token { return None; }
    legacy::integer(state.get("index")?, max_page as u64).map(|index| index as usize)
}

fn safe_size(doc: &Document, page: usize) -> Result<Size> {
    let s = doc.page_size(page)?;
    if !s.w.is_finite() || !s.h.is_finite() || !(1.0..=MAX_PAGE_SIDE).contains(&s.w)
        || !(1.0..=MAX_PAGE_SIDE).contains(&s.h) {
        return Err("Page size outside the supported range".into());
    }
    Ok(s)
}

struct Pixels {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

struct PageImage {
    bitmap: Pixels,
    x: i32,
    y: i32,
    scale: f32,
    origin_x: u32,
    origin_y: u32,
}

fn dimensions(doc: &SourceDocument, page: usize, zoomed: bool) -> Result<(f32, u32, u32)> {
    match doc {
        SourceDocument::Native(doc) => {
            let size = safe_size(doc, page)?;
            let fit = (VIEW.width() as f32 / size.w).min(VIEW.height() as f32 / size.h);
            let scale = fit * if zoomed { 2.0 } else { 1.0 };
            let (w, h) = RenderRequest::full_pixels(size, scale);
            Ok((scale, w, h))
        }
        SourceDocument::Earlier(doc) => {
            let (w, h) = doc.dimensions(page, zoomed, (VIEW.width() as u32, VIEW.height() as u32))?;
            Ok((1.0, w, h))
        }
    }
}

fn make_image(doc: &SourceDocument, page: usize, zoomed: bool, pan: &mut (u32, u32)) -> Result<PageImage> {
    let (scale, w, h) = dimensions(doc, page, zoomed)?;
    let vw = VIEW.width() as u32;
    let vh = VIEW.height() as u32;
    pan.0 = pan.0.min(w.saturating_sub(vw));
    pan.1 = pan.1.min(h.saturating_sub(vh));
    let region = PixelRect::new(pan.0, pan.1, vw.min(w), vh.min(h));
    let data = match doc {
        SourceDocument::Native(doc) => {
            let mut req = RenderRequest::page(page, scale).region(region);
            // Keep work on the calling thread; the region bounds the zoomed page allocation.
            req.display_list = false;
            let bitmap = doc.render(&req, &CancelToken::new())?;
            if bitmap.width != region.w || bitmap.height != region.h || bitmap.truncated {
                return Err("Page exceeds the renderer's drawing budget".into());
            }
            bitmap.data
        }
        SourceDocument::Earlier(doc) => doc.render(page, zoomed, (w, h), (region.x, region.y, region.w, region.h))?,
    };
    if data.len() != region.w as usize * region.h as usize * 4 {
        return Err("Renderer returned an unexpected bitmap size".into());
    }
    Ok(PageImage {
        bitmap: Pixels { width: region.w, height: region.h, data },
        x: VIEW.x0 + (VIEW.width() - region.w as i32) / 2,
        y: VIEW.y0 + (VIEW.height() - region.h as i32) / 2,
        scale, origin_x: region.x, origin_y: region.y,
    })
}

struct Reader {
    doc: SourceDocument,
    token: Option<String>,
    journal: Journal,
    data_dir: PathBuf,
    title: String,
    page: usize,
    zoomed: bool,
    pan: (u32, u32),
    image: Option<PageImage>,
    error: Option<String>,
    query: String,
    editing: bool,
    keyboard: Keyboard,
    search_task: Option<SearchTask>,
    hits: Vec<LocatedMatch>,
    capped: bool,
    hit: Option<usize>,
    highlight: Option<SearchHit>,
    search_message: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Open, Previous, Next, Zoom, Search, Find, Cancel, NextHit, StopSearch,
}

fn control_rect(action: Action) -> Rect {
    match action {
        Action::Open | Action::Cancel => OPEN,
        Action::Previous => Rect::new(32, 1360, 184, 1458),
        Action::Next => Rect::new(200, 1360, 352, 1458),
        Action::Zoom => Rect::new(368, 1360, 520, 1458),
        Action::Search => Rect::new(536, 1360, 688, 1458),
        Action::Find => Rect::new(480, 276, 688, 362),
        Action::NextHit | Action::StopSearch => Rect::new(484, 1308, 688, 1354),
    }
}

impl Reader {
    fn launch() -> Result<Self> {
        let data_dir = data_dir();
        let (loaded, error) = match load_current(&data_dir) {
            Ok(Some(doc)) => (doc, None),
            Ok(None) => (sample()?, None),
            Err(e) => (sample()?, Some(e.to_string())),
        };
        let mut journal = Journal::new(APP);
        let previous = previous_token(&mut journal, &data_dir);
        let page = restore_position(&mut journal, &data_dir, &loaded);
        let title = loaded.doc.title();
        let mut reader = Self {
            doc: loaded.doc, token: loaded.token, journal, data_dir, title,
            page, zoomed: false, pan: (0, 0),
            image: None, error: None, query: String::new(), editing: false,
            keyboard: Keyboard::with_action("search"), search_task: None,
            hits: Vec::new(), capped: false, hit: None, highlight: None,
            search_message: String::new(),
        };
        reader.search_message = reader.default_search_message();
        reader.render_image();
        if error.is_some() { reader.error = error; }
        reader.remember();
        if reader.image.is_some() {
            if let Some(current) = &reader.token {
                retire_previous(&reader.data_dir, previous.as_deref(), current);
            }
        }
        Ok(reader)
    }

    fn default_search_message(&self) -> String {
        if self.doc.is_searchable() { String::new() } else { "Reimport PDF to search".into() }
    }

    fn dimensions(&self) -> Result<(f32, u32, u32)> {
        dimensions(&self.doc, self.page, self.zoomed)
    }

    fn make_image(&mut self) -> Result<PageImage> {
        make_image(&self.doc, self.page, self.zoomed, &mut self.pan)
    }

    fn remember(&mut self) {
        if self.image.is_some() {
            if let Some(token) = &self.token {
                self.journal.save_str(&format!("{token}:{}", self.page));
            }
        }
    }

    fn render_image(&mut self) {
        self.image = None;
        match self.make_image() {
            Ok(image) => {
                if self.token.is_none() {
                    eprintln!("PDF Reader sample page {} / {} rendered {}x{} (zoom {})",
                        self.page + 1, self.doc.page_count(), image.bitmap.width, image.bitmap.height,
                        if self.zoomed { 2 } else { 1 });
                }
                self.image = Some(image);
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn move_to(&mut self, page: usize) {
        self.page = page.min(self.doc.page_count().saturating_sub(1));
        self.pan = (0, 0);
        self.render_image();
        self.remember();
    }

    fn reload(&mut self) {
        let candidate = load_current(&self.data_dir).and_then(|doc| match doc {
            Some(doc) => Ok(doc),
            None => sample(),
        });
        let loaded = match candidate {
            Ok(doc) => doc,
            Err(e) => { self.error = Some(e.to_string()); return; }
        };
        let page = restore_position(&mut self.journal, &self.data_dir, &loaded);
        let mut pan = (0, 0);
        // Keep the current document available if validation/rasterisation of a replacement fails.
        let image = match make_image(&loaded.doc, page, false, &mut pan) {
            Ok(image) => image,
            Err(e) => { self.error = Some(e.to_string()); return; }
        };
        let previous = self.token.clone();
        self.title = loaded.doc.title();
        self.doc = loaded.doc;
        self.token = loaded.token;
        self.page = page;
        self.zoomed = false;
        self.pan = pan;
        self.image = Some(image);
        self.error = None;
        self.clear_search();
        self.query.clear();
        self.search_message = self.default_search_message();
        self.remember();
        if let Some(current) = &self.token {
            retire_previous(&self.data_dir, previous.as_deref(), current);
        }
    }

    fn clear_search(&mut self) {
        self.search_task = None;
        self.hits.clear();
        self.capped = false;
        self.hit = None;
        self.highlight = None;
    }

    fn begin_search(&mut self) {
        self.editing = false;
        self.clear_search();
        if self.query.trim().is_empty() {
            self.search_message.clear();
            return;
        }
        if !self.doc.is_searchable() {
            self.search_message = self.default_search_message();
            return;
        }
        match SearchTask::new(&self.query) {
            Ok(task) => {
                self.search_task = Some(task);
                self.search_message = format!("Search 0/{}", self.doc.page_count());
            }
            Err(_) => self.search_message = "Invalid search".into(),
        }
    }

    fn advance_search(&mut self) {
        let (Some(task), SourceDocument::Native(doc)) = (&mut self.search_task, &self.doc) else { return; };
        match task.advance(doc) {
            Ok(false) => {
                self.search_message = format!("Search {}/{}", task.scanned, doc.page_count());
                return;
            }
            Ok(true) => {}
            Err(error) => {
                self.clear_search();
                self.search_message = "Search stopped".into();
                self.error = Some(error.to_string());
                return;
            }
        }
        let task = self.search_task.take().expect("active search");
        self.hits = task.matches;
        self.capped = task.capped;
        if self.hits.is_empty() {
            self.search_message = "No matches".into();
        } else {
            self.select_hit(0);
        }
    }

    fn select_hit(&mut self, index: usize) {
        if self.hits.is_empty() { return; }
        let index = index % self.hits.len();
        let selected = self.hits[index];
        self.hit = Some(index);
        if self.zoomed || selected.page != self.page || self.image.is_none() {
            self.zoomed = false;
            self.move_to(selected.page);
        } else {
            // Another hit on the fitted page only changes its highlight.
            self.error = None;
        }
        self.highlight = None;
        if let SourceDocument::Native(doc) = &self.doc {
            match doc.resolve_matches(selected.page, &[selected.offset]) {
                Ok(hits) => self.highlight = hits.into_iter().next(),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        let more = if self.capped { "+" } else { "" };
        self.search_message = format!("{}/{}{more} matches", index + 1, self.hits.len());
    }

    fn enabled(&self, a: Action) -> bool {
        if self.search_task.is_some() { return a == Action::StopSearch; }
        match a {
            Action::Previous => self.page > 0,
            Action::Next => self.page + 1 < self.doc.page_count(),
            Action::NextHit => self.hits.len() > 1,
            Action::Search => self.doc.is_searchable(),
            Action::Find => self.doc.is_searchable() && !self.query.trim().is_empty(),
            Action::StopSearch => false,
            _ => true,
        }
    }

    fn actions(&self) -> &'static [Action] {
        if self.editing {
            &[Action::Cancel, Action::Find]
        } else if self.search_task.is_some() {
            &[Action::Open, Action::Previous, Action::Next, Action::Zoom, Action::Search, Action::StopSearch]
        } else {
            &[Action::Open, Action::Previous, Action::Next, Action::Zoom, Action::Search, Action::NextHit]
        }
    }

    fn activate(&mut self, a: Action) {
        if !self.enabled(a) { return; }
        match a {
            Action::Open => self.reload(),
            Action::Previous => self.move_to(self.page - 1),
            Action::Next => self.move_to(self.page + 1),
            Action::Zoom => {
                self.zoomed = !self.zoomed;
                if let Ok((_, w, h)) = self.dimensions() {
                    self.pan = (w.saturating_sub(VIEW.width() as u32) / 2,
                                h.saturating_sub(VIEW.height() as u32) / 2);
                }
                self.render_image();
            }
            Action::Search => {
                self.editing = true;
                self.keyboard = Keyboard::with_action("search");
                self.keyboard.stand();
            }
            Action::Find => self.begin_search(),
            Action::Cancel => self.editing = false,
            Action::NextHit => self.select_hit(self.hit.unwrap_or(0) + 1),
            Action::StopSearch => {
                self.clear_search();
                self.search_message = "Search canceled".into();
            }
        }
    }

    fn pan_by(&mut self, dx: i32, dy: i32) {
        if !self.zoomed { return; }
        self.pan.0 = self.pan.0.saturating_add_signed(-dx);
        self.pan.1 = self.pan.1.saturating_add_signed(-dy);
        self.render_image();
    }

    fn button_label(&self, a: Action) -> (&'static str, &'static str) {
        match a {
            Action::Open => ("reload", "Reload"),
            Action::Previous => ("previous", "Prev"),
            Action::Next => ("next", "Next"),
            Action::Zoom => ("zoom", if self.zoomed {"Fit"} else {"Zoom"}),
            Action::Search => ("search", "Find"),
            Action::Find => ("find", "Search"),
            Action::Cancel => ("cancel", "Cancel"),
            Action::NextHit => ("next-hit", "Next hit"),
            Action::StopSearch => ("stop-search", "Stop"),
        }
    }

    fn source_label(&self) -> &'static str {
        if self.token.is_none() { "Sample PDF" }
        else if self.doc.is_searchable() { "Imported PDF" }
        else { "Earlier PDF import" }
    }

    fn display_title(&self) -> &str {
        if self.title.trim().is_empty() { self.source_label() } else { &self.title }
    }

    fn headline(&self) -> String {
        format!("{} / {}", self.page + 1, self.doc.page_count())
    }

    fn publish(&self) {
        let mut page = UiElement::from_rect("page", "label", "Page", PAGE_LABEL);
        page.value = Some(self.headline());
        let mut status = UiElement::from_rect("source", "label", "Document", SOURCE);
        status.value = Some(self.source_label().into());
        let mut elements = vec![status];
        if self.editing {
            // Search text can contain private document information. Publish the control without its value.
            let query = UiElement::from_rect("query", "text-field", "Find text", Rect::new(32, 276, 464, 362));
            elements.push(query);
        } else {
            elements.push(page);
            let mut result = UiElement::from_rect("search-status", "label", "Search result", SEARCH_LABEL);
            result.value = Some(self.search_message.clone());
            elements.push(result);
        }
        for &a in self.actions() {
            let (id, label) = self.button_label(a);
            if a == Action::NextHit && self.hits.is_empty() { continue; }
            let mut el = UiElement::from_rect(id, "button", label, control_rect(a));
            el.enabled = self.enabled(a);
            if a == Action::Zoom { el.value = Some(if self.zoomed { "200%" } else { "Fit" }.into()); }
            elements.push(el);
        }
        if let Err(e) = publish(&UiTreeSnapshot {
            app: APP.into(), elements, editing: self.editing, searching: self.editing || self.search_task.is_some(),
            scroll_y: self.pan.1 as i32,
        }) { eprintln!("semantic publish: {e}"); }
    }
}

fn show_control(c: &mut Canvas, f: &Typography, reader: &Reader, a: Action, pressed: Option<Action>) {
    let (_, label) = reader.button_label(a);
    let r = control_rect(a);
    let scale = fp::SCALE;
    let tone = if !reader.enabled(a) { parts::Tone::Quiet } else if a == Action::Find { parts::Tone::Accent } else { parts::Tone::Key };
    parts::key(c, f, r.x0 as f32 / scale, r.y0 as f32 / scale, r.width() as f32 / scale,
        r.height() as f32 / scale, label, None, tone, reader.enabled(a) && pressed == Some(a));
}

fn render(c: &mut Canvas, f: &Typography, fonts: &Fonts, r: &Reader, pressed: Option<Action>) {
    parts::ground(c);
    parts::title(c, f, "PDF Reader", false);
    parts::one_line(c, f, fp::t().label, r.display_title(), 16.0, 106.0, 210.0, fp::g().ink_2);
    if r.editing {
        show_control(c, f, r, Action::Cancel, pressed);
        parts::search(c, f, 16.0, 138.0, 216.0, "Find text", &r.query, true);
        show_control(c, f, r, Action::Find, pressed);
        parts::note(c, f, "Searches the PDF’s own text layer on this device.", 16.0, 199.0, 328.0);
        r.keyboard.draw(c, fonts);
    } else {
        show_control(c, f, r, Action::Open, pressed);
        c.fill(VIEW, rgb(225, 225, 225));
        if let Some(image) = &r.image {
            // The core returns straight-alpha RGBA, while Violet's canvas uses opaque 0xAARRGGBB.
            let b = &image.bitmap;
            for row in 0..b.height as usize {
                let dest = (image.y as usize + row) * c.w + image.x as usize;
                let src = row * b.width as usize * 4;
                for (dst, rgba) in c.px[dest..dest + b.width as usize].iter_mut()
                    .zip(b.data[src..src + b.width as usize * 4].chunks_exact(4)) {
                    *dst = rgb(rgba[0], rgba[1], rgba[2]);
                }
            }
            if let Some(hit) = r.highlight.as_ref().filter(|hit| hit.page == r.page) {
                for rect in &hit.rects {
                    let highlight = Rect::new(
                        image.x + (rect.x0 * image.scale) as i32 - image.origin_x as i32,
                        image.y + (rect.y0 * image.scale) as i32 - image.origin_y as i32,
                        image.x + (rect.x1 * image.scale).ceil() as i32 - image.origin_x as i32,
                        image.y + (rect.y1 * image.scale).ceil() as i32 - image.origin_y as i32
                    ).intersect(VIEW);
                    if !highlight.is_empty() {
                        for y in highlight.y0..highlight.y1 {
                            let row = y as usize * c.w;
                            for p in &mut c.px[row + highlight.x0 as usize..row + highlight.x1 as usize] {
                                *p = violet::canvas::mix(*p, rgb(255, 229, 50), 0.35);
                            }
                        }
                    }
                }
            }
        }
        if let Some(error) = &r.error {
            c.fill(Rect::new(VIEW.x0, VIEW.y0, VIEW.x1, VIEW.y0 + 148), fp::g().chassis);
            parts::note(c, f, error, 24.0, 142.0, 310.0);
        }
        parts::one_line(c, f, fp::t().label, &r.headline(), 16.0, 657.0, 92.0, fp::g().ink_1);
        parts::one_line(c, f, fp::t().label, &r.search_message, 110.0, 657.0, 128.0, fp::g().ink_2);
        if r.search_task.is_some() { show_control(c, f, r, Action::StopSearch, pressed); }
        else if !r.hits.is_empty() { show_control(c, f, r, Action::NextHit, pressed); }
        for a in [Action::Previous, Action::Next, Action::Zoom, Action::Search] {
            show_control(c, f, r, a, pressed);
        }
        fp::home_indicator(c);
    }
}

fn gui() -> Result<()> {
    let mut r = Reader::launch()?;
    let mut screen = Screen::open()?;
    let events = violet::events()?;
    let mut c = screen.canvas();
    let f = Typography::load();
    let fonts = Fonts::load();
    let mut pressed = None;
    let mut drag = None;
    let mut keyboard_touch = false;
    let mut active = true;
    render(&mut c, &f, &fonts, &r, pressed);
    screen.show_all(&c);
    r.publish();
    let mut last_present = Instant::now();
    loop {
        let e = if active && r.search_task.is_some() && pressed != Some(Action::StopSearch) {
            match events.try_recv() {
                Ok(e) => e,
                Err(TryRecvError::Empty) => {
                    // Between each page, pending input and lifecycle messages have
                    // priority. Keep progress at a modest presentation rate.
                    r.advance_search();
                    if r.search_task.is_none() || last_present.elapsed() >= Duration::from_millis(100) {
                        render(&mut c, &f, &fonts, &r, pressed);
                        screen.show_all(&c);
                        r.publish();
                        last_present = Instant::now();
                    }
                    continue;
                }
                Err(TryRecvError::Disconnected) => break,
            }
        } else {
            match events.recv() {
                Ok(e) => e,
                Err(_) => break,
            }
        };
        if e.kind == device::LIFECYCLE {
            match e.value {
                device::FOCUS_GAINED => { active = true; fp::refresh(); }
                device::FOCUS_LOST => {
                    active = false;
                    pressed = None;
                    drag = None;
                    keyboard_touch = false;
                    continue;
                }
                device::LOW_MEMORY => {
                    if let SourceDocument::Native(doc) = &r.doc { doc.trim_text(); }
                    continue;
                }
                device::QUIT => break,
                _ => continue,
            }
        } else if active {
            if r.editing && (keyboard_touch || (e.kind == device::TOUCH_DOWN && e.y >= keyboard::TOP)) {
                keyboard_touch = e.kind != device::TOUCH_UP;
                for key in r.keyboard.touch(e.kind, e.x, e.y, &r.query) {
                    if key == Key::Go { r.begin_search(); break; }
                    r.keyboard.press(key, &mut r.query, 80);
                }
            } else if r.editing && keyboard::from_event(&e).is_some() {
                let key = keyboard::from_event(&e).expect("keyboard event");
                if key == Key::Go { r.begin_search(); } else { r.keyboard.press(key, &mut r.query, 80); }
            } else {
                match e.kind {
                    device::TOUCH_DOWN => {
                        pressed = r.actions().iter().copied().find(|&a| r.enabled(a)
                            && (a != Action::NextHit || !r.hits.is_empty())
                            && control_rect(a).contains(e.x, e.y));
                        if pressed.is_none() && !r.editing && r.search_task.is_none() && VIEW.contains(e.x, e.y) {
                            drag = Some((e.x, e.y));
                        }
                    }
                    device::TOUCH_MOVE if pressed.is_some_and(|a| !control_rect(a).contains(e.x, e.y)) => {
                        pressed = None;
                    }
                    device::TOUCH_MOVE => continue,
                    device::TOUCH_UP => {
                        if let Some(a) = pressed.take().filter(|&a| control_rect(a).contains(e.x, e.y)) {
                            r.activate(a);
                        } else if let Some((x, y)) = drag.take() {
                            let (dx, dy) = (e.x - x, e.y - y);
                            if dx.abs() + dy.abs() > 15 {
                                if r.zoomed { r.pan_by(dx, dy); }
                                else if dx.abs() > 110 && dx.abs() > dy.abs() {
                                    if dx < 0 && r.enabled(Action::Next) { r.activate(Action::Next); }
                                    if dx > 0 && r.enabled(Action::Previous) { r.activate(Action::Previous); }
                                }
                            }
                        }
                        drag = None;
                    }
                    _ => continue,
                }
            }
        } else { continue; }
        render(&mut c, &f, &fonts, &r, pressed);
        screen.show_all(&c);
        r.publish();
        last_present = Instant::now();
    }
    Ok(())
}

fn self_test(output: Option<&str>) -> Result<()> {
    let doc = open_pdf(DEMO.to_vec())?;
    assert_eq!(doc.page_count(), 2);
    for page in 0..2 {
        let text = doc.text_page(page)?;
        assert!(!text.find("efficiency", SearchOptions::default()).is_empty());
        let text = text.text();
        assert!(text.contains(if page == 0 {"Quarterly brief"} else {"Action plan"}));
        let rendered = doc.render(&RenderRequest::page(page, 1.25), &CancelToken::new())?;
        assert!(!rendered.truncated);
        assert!(rendered.data.chunks_exact(4).filter(|p| p[0] != p[2]).count() > 1000);
        println!("page {}: {}x{}, {} extracted bytes, search verified", page + 1, rendered.width, rendered.height, text.len());
        if let Some(dir) = output {
            use std::io::Write;
            let path = Path::new(dir).join(format!("page-{}.ppm", page + 1));
            let mut file = File::create(path)?;
            writeln!(file, "P6\n{} {}\n255", rendered.width, rendered.height)?;
            let mut rgb = Vec::with_capacity(rendered.width as usize * rendered.height as usize * 3);
            for p in rendered.data.chunks_exact(4) { rgb.extend_from_slice(&p[..3]); }
            file.write_all(&rgb)?;
        }
    }
    assert!(open_pdf(b"not a pdf".to_vec()).is_err());
    println!("native Darkline PDF open, render, text, search and invalid-input checks passed");
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let result = if args.get(1).is_some_and(|s| s == "--self-test") {
        self_test(args.get(2).map(String::as_str))
    } else if args.get(1).is_some_and(|s| s == "--validate") {
        args.get(2).ok_or_else(|| "Specify a PDF file".into()).and_then(|path| {
            let doc = open_pdf(read_bounded(Path::new(path), MAX_DOCUMENT)?)?;
            for page in 0..doc.page_count() { safe_size(&doc, page)?; }
            let count = doc.page_count();
            make_image(&SourceDocument::Native(doc), 0, false, &mut (0, 0))?;
            println!("Validated {count} PDF pages and first page raster");
            Ok(())
        })
    } else { gui() };
    if let Err(e) = result {
        eprintln!("pdfreader: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_package_recognizes_native_and_earlier_imports() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("pdfreader-marker-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            assert!(load_current(&dir)?.is_none());
            let native = native_token(DEMO);
            let native_path = dir.join(format!("pdfreader.{native}"));
            std::fs::write(&native_path, DEMO)?;
            std::fs::write(dir.join("pdfreader.doc"), &native)?;
            let loaded = load_current(&dir)?.unwrap();
            assert!(loaded.doc.is_searchable());
            assert_eq!(loaded.doc.page_count(), 2);
            let image = make_image(&loaded.doc, 0, false, &mut (0, 0))?;
            assert!(!image.bitmap.data.is_empty());
            std::fs::write(dir.join("pdfreader.123abc"), legacy::synthetic_packet(false))?;
            std::fs::write(dir.join("pdfreader.doc"), "123abc")?;
            let loaded = load_current(&dir)?.unwrap();
            assert!(!loaded.doc.is_searchable());
            assert_eq!(loaded.doc.page_count(), 1);
            let image = make_image(&loaded.doc, 0, false, &mut (0, 0))?;
            assert_eq!(image.bitmap.data, [250, 20, 10, 255, 15, 30, 200, 255]);
            std::fs::write(dir.join("pdfreader.page"), br#"{"token":"123abc","index":0}"#)?;
            assert_eq!(previous_position(&dir, "123abc", 0), Some(0));
            assert_eq!(previous_position(&dir, "987abc", 2), None);
            retire_previous(&dir, Some(&native), "123abc");
            assert!(!native_path.exists());
            std::fs::write(&native_path, b"substituted bytes")?;
            retire_previous(&dir, Some(&native), "987abc");
            assert!(native_path.exists());
            std::fs::write(dir.join("pdfreader.doc"), &native)?;
            assert!(load_current(&dir).is_err());
            std::fs::write(dir.join("pdfreader.doc"), "../private")?;
            assert!(load_current(&dir).is_err());
            Ok(())
        })();
        std::fs::remove_dir_all(dir)?;
        result
    }
}
