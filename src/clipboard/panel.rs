//! The clipboard panel: a scrolling strip of cards (text, links, pictures,
//! files) with tabs, search, pin, delete, copy back and drag out.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::System::Ole::DROPEFFECT_COPY;
use windows::Win32::System::SystemInformation::GetTickCount64;

use super::dragout::{self, DragPayload};
use super::imaging;
use crate::i18n::{tr, trf};
use super::shots::{self, Shot};
use super::store::{ClipItem, ClipKind, ClipStore, MAX_IMAGE_BYTES, MAX_IMAGE_DIR_BYTES, accept_text, classify_text, prune_images};
use super::watch::{self, Captured, Payload};
use crate::config::Rgba;
use crate::events::AppEvent;
use crate::kept;
use crate::layout::RectF;
use crate::log;
use crate::panels::{Ctx, Panel, PanelId};
use crate::render::device::RenderDevice;
use crate::render::image::{decode_art, exe_icon};
use crate::ui::field::Field;
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};

const HEAD_H: f32 = 26.0;
const CARD_W: f32 = 132.0;
const CARD_GAP: f32 = 10.0;
const CARD_R: f32 = 14.0;
const FOOT_H: f32 = 26.0;
const SEARCH_W: f32 = 150.0;
const THUMB_PX: u32 = 256;
const MAX_THUMBS: usize = 24;
const SAVE_EVERY_MS: u64 = 1000;
/// How long a bin (in Notes and Screen time) waits for the confirming second click.
const CLEAR_CONFIRM_MS: u64 = 3000;
/// Win+PrtSc saves a picture and copies it too: within this time the two are
/// the same screenshot.
const SAME_SHOT_MS: u64 = 10_000;
const ASK_BUTTON_H: f32 = 30.0;
const DANGER: Rgba = Rgba(0xFF, 0x45, 0x3A, 0xFF);
const WHEEL_STEP: f32 = 60.0;

const GLYPH_TEXT: char = '\u{E8A5}';
const GLYPH_LINK: char = '\u{E71B}';
const GLYPH_IMAGE: char = '\u{EB9F}';
const GLYPH_FILES: char = '\u{E8B7}';
const GLYPH_PIN: char = '\u{E718}';
/// "Blocked": keep no more copies from this app.
const GLYPH_SKIP_APP: char = '\u{E733}';
const GLYPH_PINNED: char = '\u{E840}';
const GLYPH_DELETE: char = '\u{E74D}';
const GLYPH_SEARCH: char = '\u{E721}';
const GLYPH_PAUSE: char = '\u{E769}';
const GLYPH_RECORD: char = '\u{E768}';
const GLYPH_EMPTY: char = '\u{E77F}';
const GLYPH_LOCK: char = '\u{E72E}';

const TABS: [(&str, Option<ClipKind>); 5] = [
    (k!("All"), None),
    (k!("Text"), Some(ClipKind::Text)),
    (k!("Links"), Some(ClipKind::Link)),
    (k!("Images"), Some(ClipKind::Image)),
    (k!("Files"), Some(ClipKind::Files)),
];

#[derive(Clone, Debug, PartialEq)]
pub enum ClipAction {
    Tab(Option<ClipKind>),
    FocusSearch,
    Copy(u64),
    Pin(u64, bool),
    Delete(u64),
    /// The bin: asks first.
    AskClear,
    CancelClear,
    /// The answer; `pinned`: those too.
    Clear { pinned: bool },
    TogglePause,
    /// Keep no more copies from the app item `0` came from (#22).
    SkipApp(u64),
    DragStart(u64),
}

/// Short "how long ago" for a card footer.
pub fn relative_time(now_ms: i64, at_ms: i64) -> String {
    let s = (now_ms - at_ms).max(0) / 1000;
    match s {
        0..60 => tr("now").into(),
        60..3600 => trf("{}m", &[&(s / 60)]),
        3600..86_400 => trf("{}h", &[&(s / 3600)]),
        _ => trf("{}d", &[&(s / 86_400)]),
    }
}

/// Keeps the strip's scroll offset between the first and last card.
pub fn clamp_scroll(offset: f32, count: usize, card: f32, gap: f32, view: f32) -> f32 {
    let content = count as f32 * (card + gap) - gap;
    offset.clamp(0.0, (content - view).max(0.0))
}

/// Such a bin clears only on a second click made soon after the first.
pub fn clear_confirmed(armed_at: Option<u64>, now: u64) -> bool {
    armed_at.is_some_and(|t| now.saturating_sub(t) <= CLEAR_CONFIRM_MS)
}

/// Pairs each screenshot Windows saved with its copy on the clipboard,
/// whichever comes first, so it is in the history once. Each is used up by its
/// other half: the same screen taken twice is there twice.
#[derive(Default)]
struct Pairs {
    /// Items that came from the clipboard, and when.
    copied: Vec<(u64, u64)>,
    /// Pictures that came from the folder (`shots::pixels_of`), and when.
    saved: Vec<(u64, u64)>,
}

impl Pairs {
    fn forget_old(&mut self, now: u64) {
        self.copied.retain(|(_, at)| now.saturating_sub(*at) <= SAME_SHOT_MS);
        self.saved.retain(|(_, at)| now.saturating_sub(*at) <= SAME_SHOT_MS);
    }

    /// A picture was copied: true when it was already added from the folder.
    /// `pixels` is only asked when there is something to compare with.
    fn was_saved(&mut self, now: u64, pixels: impl FnOnce() -> Option<u64>) -> bool {
        self.forget_old(now);
        if self.saved.is_empty() {
            return false;
        }
        let Some(p) = pixels() else { return false };
        let at = self.saved.iter().position(|(s, _)| *s == p);
        at.map(|i| self.saved.remove(i)).is_some()
    }

    /// A screenshot was saved: true when it was already added as a copy.
    fn was_copied(&mut self, now: u64, pixels: u64, of_item: impl Fn(u64) -> Option<u64>) -> bool {
        self.forget_old(now);
        let at = self.copied.iter().position(|(id, _)| of_item(*id) == Some(pixels));
        at.map(|i| self.copied.remove(i)).is_some()
    }
}

/// The host of a link, for the card's headline.
pub fn link_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    host.strip_prefix("www.").unwrap_or(host)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub fn tick_ms() -> u64 {
    unsafe { GetTickCount64() }
}

fn faint(c: Rgba, a: u8) -> Rgba {
    Rgba(c.0, c.1, c.2, a)
}

fn dir() -> PathBuf {
    let d = crate::config::data_dir().join("clipboard");
    let _ = std::fs::create_dir_all(d.join("images"));
    d
}

/// Pictures are encrypted in the history, but what is dragged out has to be a
/// file others can read. It lies here until the next one, or the next start.
fn out_dir() -> PathBuf {
    crate::config::data_dir().join("clipboard").join("out")
}

fn read_picture(file: &str) -> std::io::Result<Vec<u8>> {
    kept::read(&dir().join("images").join(file))
}

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

pub struct ClipPanel {
    store: ClipStore,
    next_id: u64,
    tab: Option<ClipKind>,
    search: Field,
    paused: bool,
    scroll: f32,
    thumbs: HashMap<u64, ID2D1Bitmap1>,
    dirty: bool,
    last_save: u64,
    max_items: usize,
    /// The bin was clicked: the question is on the tab in place of the cards.
    asking: bool,
    pairs: Pairs,
}

impl ClipPanel {
    pub fn new() -> Self {
        // All of it: how many are kept is only known once there is a config
        // (`follow_limit`), and the usual number may be less than was chosen.
        let max = usize::MAX;
        let store = ClipStore::load(&dir().join("history.json"), max);
        let _ = std::fs::remove_dir_all(out_dir());
        let next_id = store.items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        ClipPanel {
            store,
            next_id,
            tab: None,
            search: Field::default(),
            paused: false,
            scroll: 0.0,
            thumbs: HashMap::new(),
            dirty: false,
            last_save: 0,
            max_items: max,
            asking: false,
            pairs: Pairs::default(),
        }
    }

    /// Keeps as many items as Settings says.
    fn follow_limit(&mut self, max: usize) {
        if self.max_items != max {
            self.max_items = max;
            let dropped = self.store.set_max(max);
            self.delete_files(dropped);
        }
    }

    fn save(&mut self, force: bool) {
        if !self.dirty || (!force && tick_ms().saturating_sub(self.last_save) < SAVE_EVERY_MS) {
            return;
        }
        if let Err(e) = self.store.save(&dir().join("history.json")) {
            log::debug(&format!("clipboard save failed: {e}"));
            return;
        }
        self.dirty = false;
        self.last_save = tick_ms();
    }

    fn delete_files(&mut self, files: Vec<String>) {
        let images = dir().join("images");
        for f in files {
            let _ = std::fs::remove_file(images.join(&f));
        }
    }

    /// Keeps the picture folder under its size cap.
    fn prune_image_dir(&mut self) {
        let images = dir().join("images");
        let sizes: Vec<(String, u64, bool, i64)> = self
            .store
            .items
            .iter()
            .filter_map(|i| {
                let f = i.image_file.clone()?;
                let len = std::fs::metadata(images.join(&f)).map(|m| m.len()).unwrap_or(0);
                Some((f, len, i.pinned, i.at_ms))
            })
            .collect();
        for f in prune_images(&sizes, MAX_IMAGE_DIR_BYTES) {
            if let Some(i) = self.store.items.iter().find(|i| i.image_file.as_deref() == Some(f.as_str())) {
                let id = i.id;
                self.store.remove(id);
            }
            let _ = std::fs::remove_file(images.join(&f));
        }
    }

    fn item(&self, id: u64, kind: ClipKind) -> ClipItem {
        ClipItem { id, kind, text: None, files: vec![], image_file: None, pinned: false, at_ms: now_unix_ms(), private: false, app: None }
    }

    fn capture(&mut self, c: Captured, private: bool, app: Option<String>, dev: &RenderDevice) {
        let id = self.next_id;
        let item = match c {
            Captured::Files(files) => ClipItem { files, ..self.item(id, ClipKind::Files) },
            Captured::Text(t) if accept_text(&t) => ClipItem { kind: classify_text(&t), text: Some(t), ..self.item(id, ClipKind::Text) },
            Captured::Text(_) => return,
            Captured::Image(bytes) => {
                let png = match imaging::to_png(&bytes) {
                    Ok(p) if p.len() <= MAX_IMAGE_BYTES => p,
                    Ok(_) => return,
                    Err(e) => {
                        log::debug(&format!("clipboard image skipped: {e}"));
                        return;
                    }
                };
                let now = tick_ms();
                if self.pairs.was_saved(now, || shots::pixels_of(&png)) {
                    return;
                }
                let Some(item) = self.picture(id, &png) else { return };
                self.pairs.copied.push((id, now));
                item
            }
        };
        self.keep(ClipItem { private, app, ..item }, dev);
    }

    /// Win+PrtSc: the picture Windows saved, unless its copy is here already.
    fn add_shot(&mut self, shot: &Shot, dev: &RenderDevice) -> bool {
        let now = tick_ms();
        let items = &self.store.items;
        let of_item = |id: u64| {
            let file = items.iter().find(|i| i.id == id)?.image_file.as_deref()?;
            shots::pixels_of(&read_picture(file).ok()?)
        };
        if self.pairs.was_copied(now, shot.pixels, of_item) {
            return false;
        }
        let Some(item) = self.picture(self.next_id, &shot.png) else { return false };
        self.pairs.saved.push((shot.pixels, now));
        self.keep(item, dev);
        true
    }

    /// A new item for a picture, once it is in its folder.
    fn picture(&self, id: u64, png: &[u8]) -> Option<ClipItem> {
        let name = format!("{id}.png");
        if let Err(e) = kept::write_sealed(&dir().join("images").join(&name), png) {
            log::debug(&format!("clipboard image save failed: {e}"));
            return None;
        }
        Some(ClipItem { image_file: Some(name), ..self.item(id, ClipKind::Image) })
    }

    /// Puts a new item (`next_id`) on top.
    fn keep(&mut self, item: ClipItem, dev: &RenderDevice) {
        let id = item.id;
        self.next_id += 1;
        let dropped = self.store.add(item);
        self.delete_files(dropped);
        self.prune_image_dir();
        self.load_thumb(id, dev);
        self.scroll = 0.0;
        self.dirty = true;
        self.save(false);
    }

    fn load_thumb(&mut self, id: u64, dev: &RenderDevice) {
        if self.thumbs.contains_key(&id) {
            return;
        }
        let Some(item) = self.store.items.iter().find(|i| i.id == id) else { return };
        let bmp = match (&item.kind, &item.image_file, item.files.first()) {
            (ClipKind::Image, Some(f), _) => read_picture(f)
                .ok()
                .and_then(|b| decode_art(dev, &b, THUMB_PX).ok())
                .map(|a| a.bitmap),
            (ClipKind::Files, _, Some(path)) => exe_icon(dev, path).ok(),
            _ => None,
        };
        if let Some(b) = bmp {
            if self.thumbs.len() >= MAX_THUMBS {
                let keep: Vec<u64> = self.store.items.iter().take(MAX_THUMBS / 2).map(|i| i.id).collect();
                self.thumbs.retain(|k, _| keep.contains(k));
            }
            self.thumbs.insert(id, b);
        }
    }

    /// Puts an item back on the clipboard; true when it worked.
    fn copy_back(&mut self, id: u64, hwnd: HWND) -> bool {
        let Some(item) = self.store.items.iter().find(|i| i.id == id).cloned() else { return false };
        let res = match item.kind {
            ClipKind::Text | ClipKind::Link => watch::write(hwnd, Payload::Text(item.text.as_deref().unwrap_or("")), item.private),
            ClipKind::Files => watch::write(hwnd, Payload::Files(&item.files), item.private),
            ClipKind::Image => {
                let Some(f) = &item.image_file else { return false };
                match read_picture(f) {
                    Ok(png) => match imaging::png_to_dib(&png) {
                        Ok(dib) => watch::write(hwnd, Payload::Image { png: &png, dib: &dib }, item.private),
                        Err(e) => Err(e),
                    },
                    Err(e) => {
                        log::debug(&format!("clipboard image missing: {e}"));
                        return false;
                    }
                }
            }
        };
        if let Err(e) = res {
            log::debug(&format!("copy back failed: {e}"));
            return false;
        }
        // Bump to the top.
        if let Some(pos) = self.store.items.iter().position(|i| i.id == id) {
            let mut it = self.store.items.remove(pos);
            it.at_ms = now_unix_ms();
            self.store.items.insert(0, it);
            self.dirty = true;
            self.save(false);
        }
        true
    }

    fn drag_out(&mut self, id: u64) {
        let Some(item) = self.store.items.iter().find(|i| i.id == id).cloned() else { return };
        let image_path = match item.image_file.as_deref().map(readable_copy).transpose() {
            Ok(p) => Vec::from_iter(p),
            Err(e) => return log::debug(&format!("clipboard image not dragged: {e}")),
        };
        let res = match item.kind {
            ClipKind::Text | ClipKind::Link => dragout::drag(DragPayload::Text(item.text.as_deref().unwrap_or("")), DROPEFFECT_COPY),
            ClipKind::Files => dragout::drag(DragPayload::Files(&item.files), DROPEFFECT_COPY),
            ClipKind::Image => dragout::drag(DragPayload::Files(&image_path), DROPEFFECT_COPY),
        };
        if let Err(e) = res {
            log::debug(&format!("drag out failed: {e}"));
        }
    }

    /// The question before anything is deleted, in place of the cards. Its
    /// buttons are far from the bin: a double click there answers nothing.
    fn draw_question(&self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let top = r.y + (r.h - 92.0).max(0.0) / 2.0;
        let t = TextStyle { size: 15.0, weight: 700, color: theme.text, align: Align::Center, ..TextStyle::default() };
        p.text(tr("Delete the whole clipboard?"), RectF { y: top, h: 22.0, ..r }, &t);
        let s = TextStyle { size: 12.0, color: theme.subtext, align: Align::Center, ..TextStyle::default() };
        p.text(&trf("Items: {}. Pinned ones go too. This can't be undone.", &[&self.store.items.len()]), RectF { y: top + 26.0, h: 18.0, ..r }, &s);
        let white = Rgba(0xFF, 0xFF, 0xFF, 0xFF);
        let mut buttons = vec![(tr("Cancel"), faint(theme.text, 0x1F), theme.text, ClipAction::CancelClear)];
        if self.store.items.iter().any(|i| i.pinned) {
            buttons.push((tr("Delete unpinned"), faint(DANGER, 0x33), DANGER, ClipAction::Clear { pinned: false }));
        }
        buttons.push((tr("Delete all"), DANGER, white, ClipAction::Clear { pinned: true }));
        let st = |color| TextStyle { size: 12.0, weight: 600, color, align: Align::Center, ..TextStyle::default() };
        let wide: Vec<f32> = buttons.iter().map(|b| (p.text_width(b.0, &st(b.2)).ceil() + 32.0).max(96.0)).collect();
        let gap = 12.0;
        let mut x = r.x + (r.w - wide.iter().sum::<f32>() - gap * (wide.len() - 1) as f32) / 2.0;
        for ((words, back, ink, does), w) in buttons.into_iter().zip(wide) {
            let b = RectF { x, y: top + 60.0, w, h: ASK_BUTTON_H };
            p.round_rect(b, ASK_BUTTON_H / 2.0, back);
            p.text(words, b, &st(ink));
            hits.push(HitRegion { rect: b, action: Action::Clip(does), drag: false });
            x += w + gap;
        }
    }

    fn draw_head(&self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let mut x = r.x;
        for (label, kind) in TABS {
            let label = tr(label);
            let on = self.tab == kind;
            let st = TextStyle {
                size: 11.5,
                weight: 600,
                color: if on { theme.text } else { theme.subtext },
                align: Align::Center,
                ..TextStyle::default()
            };
            let w = 12.0 + p.text_width(label, &st).ceil();
            let pill = RectF { x, y: r.y, w, h: r.h };
            if on {
                p.round_rect(pill, r.h / 2.0, faint(theme.text, 0x1F));
            }
            p.text(label, pill, &st);
            hits.push(HitRegion { rect: pill, action: Action::Clip(ClipAction::Tab(kind)), drag: false });
            x += w + 2.0;
        }
        // Right side: pause, clear, search.
        let right = r.x + r.w;
        let clear = RectF { x: right - 24.0, y: r.y, w: 24.0, h: r.h };
        p.icon(GLYPH_DELETE, clear, 12.0, if self.asking { DANGER } else { theme.subtext });
        hits.push(HitRegion { rect: clear, action: Action::Clip(ClipAction::AskClear), drag: false });
        let pause = RectF { x: clear.x - 26.0, w: 24.0, ..clear };
        let (g, c) = if self.paused { (GLYPH_RECORD, theme.accent) } else { (GLYPH_PAUSE, theme.subtext) };
        p.icon(g, pause, 12.0, c);
        hits.push(HitRegion { rect: pause, action: Action::Clip(ClipAction::TogglePause), drag: false });
        let search = RectF { x: pause.x - 6.0 - SEARCH_W, y: r.y, w: SEARCH_W, h: r.h };
        p.round_rect(search, r.h / 2.0, faint(theme.text, if self.search.active() { 0x24 } else { 0x14 }));
        p.icon(GLYPH_SEARCH, RectF { x: search.x + 6.0, w: 18.0, ..search }, 11.0, theme.subtext);
        let field = RectF { x: search.x + 26.0, w: search.w - 32.0, ..search };
        self.search.draw(p, field, tr("Search"), 12.0);
        hits.push(HitRegion { rect: search, action: Action::Clip(ClipAction::FocusSearch), drag: false });
        if self.paused {
            let note = RectF { x: x + 6.0, w: search.x - x - 12.0, ..r };
            p.text(tr("Paused"), note, &TextStyle { size: 11.0, weight: 600, color: theme.accent, ..TextStyle::default() });
        }
    }

    fn draw_card(&self, p: &mut Painter, r: RectF, it: &ClipItem, now: i64, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        p.round_rect(r, CARD_R, faint(theme.text, 0x12));
        let body = RectF { x: r.x + 10.0, y: r.y + 10.0, w: r.w - 20.0, h: r.h - FOOT_H - 12.0 };
        hits.push(HitRegion { rect: RectF { h: r.h - FOOT_H, ..r }, action: Action::Clip(ClipAction::Copy(it.id)), drag: false });
        match it.kind {
            ClipKind::Image => match self.thumbs.get(&it.id) {
                Some(b) => p.image(b, RectF { x: r.x + 4.0, y: r.y + 4.0, w: r.w - 8.0, h: r.h - FOOT_H - 6.0 }, CARD_R - 4.0),
                None => p.icon(GLYPH_IMAGE, body, 22.0, theme.subtext),
            },
            ClipKind::Text | ClipKind::Link if it.private => {
                p.icon(GLYPH_LOCK, RectF { w: 20.0, h: 20.0, ..body }, 14.0, theme.accent);
                let dots = TextStyle { size: 16.0, weight: 700, color: theme.text, ..TextStyle::default() };
                p.text(&"\u{2022}".repeat(8), RectF { y: body.y + 28.0, h: 22.0, ..body }, &dots);
                let st = TextStyle { size: 11.0, color: theme.subtext, ellipsis: false, ..TextStyle::default() };
                p.text(tr("Hidden (password). Click to copy it again."), RectF { y: body.y + 54.0, h: body.h - 54.0, ..body }, &st);
            }
            ClipKind::Text => {
                let st = TextStyle { size: 12.0, color: theme.text, ellipsis: false, ..TextStyle::default() };
                let t: String = it.text.as_deref().unwrap_or("").chars().take(400).collect();
                p.text(t.trim(), body, &st);
            }
            ClipKind::Link => {
                let url = it.text.as_deref().unwrap_or("").trim();
                p.icon(GLYPH_LINK, RectF { w: 20.0, h: 20.0, ..body }, 14.0, theme.accent);
                let host = TextStyle { size: 13.0, weight: 700, color: theme.text, ..TextStyle::default() };
                p.text(link_host(url), RectF { y: body.y + 24.0, h: 20.0, ..body }, &host);
                let st = TextStyle { size: 11.0, color: theme.accent, ellipsis: false, ..TextStyle::default() };
                p.text(url, RectF { y: body.y + 46.0, h: body.h - 46.0, ..body }, &st);
            }
            ClipKind::Files => {
                let icon = RectF { x: body.x, y: body.y, w: 32.0, h: 32.0 };
                match self.thumbs.get(&it.id) {
                    Some(b) => p.image(b, icon, 0.0),
                    None => p.icon(GLYPH_FILES, icon, 22.0, theme.accent),
                }
                let first = it.files.first().map_or("", |f| file_name(f));
                let name = TextStyle { size: 12.0, weight: 600, color: theme.text, ellipsis: false, ..TextStyle::default() };
                p.text(first, RectF { y: body.y + 38.0, h: 34.0, ..body }, &name);
                if it.files.len() > 1 {
                    let more = trf("+{} more", &[&(it.files.len() - 1)]);
                    let st = TextStyle { size: 11.0, color: theme.subtext, ..TextStyle::default() };
                    p.text(&more, RectF { y: body.y + 74.0, h: 16.0, ..body }, &st);
                }
            }
        }
        // Footer: kind + age, pin and delete.
        let foot = RectF { x: r.x + 10.0, y: r.y + r.h - FOOT_H, w: r.w - 14.0, h: FOOT_H - 4.0 };
        let glyph = match it.kind {
            ClipKind::Text => GLYPH_TEXT,
            ClipKind::Link => GLYPH_LINK,
            ClipKind::Image => GLYPH_IMAGE,
            ClipKind::Files => GLYPH_FILES,
        };
        p.icon(glyph, RectF { w: 14.0, ..foot }, 10.0, theme.subtext);
        let age = TextStyle { size: 10.5, weight: 600, color: theme.subtext, ..TextStyle::default() };
        p.text(&relative_time(now, it.at_ms), RectF { x: foot.x + 18.0, w: 40.0, ..foot }, &age);
        let del = RectF { x: foot.x + foot.w - 22.0, w: 22.0, ..foot };
        p.icon(GLYPH_DELETE, del, 11.0, theme.subtext);
        hits.push(HitRegion { rect: del, action: Action::Clip(ClipAction::Delete(it.id)), drag: false });
        let pin = RectF { x: del.x - 24.0, ..del };
        let (g, c) = if it.pinned { (GLYPH_PINNED, theme.accent) } else { (GLYPH_PIN, theme.subtext) };
        p.icon(g, pin, 11.0, c);
        hits.push(HitRegion { rect: pin, action: Action::Clip(ClipAction::Pin(it.id, !it.pinned)), drag: false });
        if it.app.is_some() {
            let skip = RectF { x: pin.x - 24.0, ..pin };
            p.icon(GLYPH_SKIP_APP, skip, 11.0, theme.subtext);
            hits.push(HitRegion { rect: skip, action: Action::Clip(ClipAction::SkipApp(it.id)), drag: false });
        }
    }

    fn draw_empty(&self, p: &mut Painter, r: RectF) {
        let theme = p.theme.clone();
        let mid = r.y + r.h / 2.0;
        p.icon(GLYPH_EMPTY, RectF { y: mid - 46.0, h: 30.0, ..r }, 22.0, theme.subtext);
        let (title, sub) = if self.search.text.is_empty() {
            (tr("Nothing copied yet"), tr("Copy text, links, pictures or files and they show up here"))
        } else {
            (tr("No matches"), tr("Try another word, or another tab"))
        };
        let t = TextStyle { size: 14.0, weight: 700, color: theme.text, align: Align::Center, ..TextStyle::default() };
        p.text(title, RectF { y: mid - 10.0, h: 20.0, ..r }, &t);
        let s = TextStyle { size: 12.0, color: theme.subtext, align: Align::Center, ..TextStyle::default() };
        p.text(sub, RectF { y: mid + 12.0, h: 18.0, ..r }, &s);
    }
}

impl Panel for ClipPanel {
    fn id(&self) -> PanelId {
        PanelId::Clipboard
    }

    fn on_open(&mut self, ctx: &mut Ctx) {
        self.follow_limit(ctx.cfg.clipboard.max_items);
        let ids: Vec<u64> = self.store.items.iter().take(MAX_THUMBS).map(|i| i.id).collect();
        for id in ids {
            self.load_thumb(id, ctx.dev);
        }
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.search.release();
        self.asking = false;
        self.save(true);
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        let head = RectF { h: HEAD_H, ..area };
        self.draw_head(p, head, hits);
        let strip = RectF { y: area.y + HEAD_H + 10.0, h: area.h - HEAD_H - 12.0, ..area };
        if self.asking {
            return self.draw_question(p, strip, hits);
        }
        let shown: Vec<ClipItem> = self.store.search(&self.search.text, self.tab).into_iter().cloned().collect();
        if shown.is_empty() {
            self.draw_empty(p, strip);
            return;
        }
        self.scroll = clamp_scroll(self.scroll, shown.len(), CARD_W, CARD_GAP, strip.w);
        crate::ui::scroll::report(strip, self.scroll, shown.len() as f32 * (CARD_W + CARD_GAP) - CARD_GAP, true, WHEEL_STEP);
        let now = now_unix_ms();
        p.push_clip(strip);
        for (i, it) in shown.iter().enumerate() {
            let x = strip.x + i as f32 * (CARD_W + CARD_GAP) - self.scroll;
            if x + CARD_W < strip.x || x > strip.x + strip.w {
                continue;
            }
            self.draw_card(p, RectF { x, w: CARD_W, ..strip }, it, now, hits);
        }
        p.pop_clip();
        // Cards cut off at the edges must not take clicks outside the strip.
        hits.retain(|h| !matches!(h.action, Action::Clip(_)) || h.rect.y < strip.y || overlaps(h.rect, strip));
    }

    fn on_action(&mut self, a: &Action, ctx: &mut Ctx) -> bool {
        let Action::Clip(a) = a else { return false };
        // Anything else that is clicked is a No.
        self.asking = matches!(a, ClipAction::AskClear) && !self.store.items.is_empty();
        match a {
            ClipAction::AskClear | ClipAction::CancelClear => {}
            ClipAction::Tab(k) => {
                self.tab = *k;
                self.scroll = 0.0;
            }
            ClipAction::FocusSearch => self.search.focus(ctx.hwnd),
            ClipAction::Copy(id) => {
                self.search.release();
                if self.copy_back(*id, ctx.hwnd) {
                    let (fg, class) = watch::foreground();
                    if watch::should_paste(ctx.cfg.clipboard.paste_on_click, class.as_deref(), fg == ctx.hwnd) {
                        watch::send_paste();
                    }
                }
            }
            ClipAction::SkipApp(id) => {
                let Some(app) = self.store.items.iter().find(|i| i.id == *id).and_then(|i| i.app.clone()) else { return true };
                let mut skip = ctx.cfg.clipboard.skip_apps.clone();
                if !skip.contains(&app) {
                    skip.push(app.clone());
                }
                if let Err(e) = crate::settings::edit::save_key("clipboard", "skip_apps", &crate::settings::edit::toml_array(&skip)) {
                    log::debug(&format!("clipboard: {e}"));
                }
                // Its copies that aren't pinned go too.
                let gone: Vec<u64> = self.store.items.iter().filter(|i| !i.pinned && i.app.as_deref() == Some(&app)).map(|i| i.id).collect();
                for id in gone {
                    let f = self.store.remove(id);
                    self.delete_files(f.into_iter().collect());
                    self.thumbs.remove(&id);
                }
                self.dirty = true;
                self.save(false);
            }
            ClipAction::Pin(id, on) => {
                self.store.pin(*id, *on);
                self.dirty = true;
                self.save(false);
            }
            ClipAction::Delete(id) => {
                let f = self.store.remove(*id);
                self.delete_files(f.into_iter().collect());
                self.thumbs.remove(id);
                self.dirty = true;
                self.save(false);
            }
            ClipAction::Clear { pinned } => {
                let files = if *pinned { self.store.clear_all() } else { self.store.clear_unpinned() };
                self.delete_files(files);
                let _ = std::fs::remove_dir_all(out_dir());
                let left: Vec<u64> = self.store.items.iter().map(|i| i.id).collect();
                self.thumbs.retain(|id, _| left.contains(id));
                self.scroll = 0.0;
                self.dirty = true;
                self.save(true);
            }
            ClipAction::TogglePause => self.paused = !self.paused,
            ClipAction::DragStart(id) => self.drag_out(*id),
        }
        true
    }

    fn on_event(&mut self, e: &AppEvent, ctx: &mut Ctx) -> bool {
        if !matches!(e, AppEvent::ClipboardChanged | AppEvent::ScreenshotKept(_)) || !ctx.cfg.clipboard.enabled {
            return false;
        }
        self.follow_limit(ctx.cfg.clipboard.max_items);
        if let AppEvent::ScreenshotKept(shot) = e {
            return !self.paused && self.add_shot(shot, ctx.dev);
        }
        match watch::read(ctx.hwnd, self.paused, ctx.cfg.clipboard.capture_private, &ctx.cfg.clipboard.skip_apps) {
            Some((c, private, app)) => {
                self.capture(c, private, app, ctx.dev);
                true
            }
            None => {
                self.save(false);
                false
            }
        }
    }

    fn field(&mut self) -> Option<&mut Field> {
        Some(&mut self.search)
    }

    fn on_char(&mut self, c: char, ctx: &mut Ctx) -> bool {
        if !self.search.active() {
            return false;
        }
        if c == '\u{1b}' && self.search.text.is_empty() {
            self.search.release();
            return true;
        }
        self.search.on_char(c, ctx.hwnd);
        self.scroll = 0.0;
        true
    }

    fn smooth_wheel(&self) -> bool {
        true
    }

    fn set_scroll(&mut self, v: f32) {
        self.scroll = v;
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        self.scroll -= delta as f32 / 120.0 * WHEEL_STEP;
        true
    }
}

impl Drop for ClipPanel {
    fn drop(&mut self) {
        self.save(true);
    }
}

/// Writes a kept picture where the app it is dropped on can read it; its path.
fn readable_copy(file: &str) -> std::io::Result<String> {
    let out = out_dir();
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out)?;
    let to = out.join(file);
    std::fs::write(&to, read_picture(file)?)?;
    Ok(to.to_string_lossy().into_owned())
}

fn overlaps(a: RectF, b: RectF) -> bool {
    a.x < b.x + b.w && a.x + a.w > b.x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_times_read_naturally() {
        let now = 10_000_000;
        assert_eq!(relative_time(now, now - 5_000), "now");
        assert_eq!(relative_time(now, now - 3 * 60_000), "3m");
        assert_eq!(relative_time(now, now - 5 * 3_600_000), "5h");
        assert_eq!(relative_time(now + 3 * 86_400_000, now), "3d");
        assert_eq!(relative_time(now, now + 1_000), "now", "clock skew");
    }

    #[test]
    fn scroll_stays_within_the_strip() {
        // 5 cards of 100 + 10 gap = 540 wide content; 300 view.
        assert_eq!(clamp_scroll(-50.0, 5, 100.0, 10.0, 300.0), 0.0);
        assert_eq!(clamp_scroll(1000.0, 5, 100.0, 10.0, 300.0), 240.0);
        assert_eq!(clamp_scroll(100.0, 5, 100.0, 10.0, 300.0), 100.0);
        assert_eq!(clamp_scroll(100.0, 2, 100.0, 10.0, 300.0), 0.0, "fits: no scroll");
    }

    #[test]
    fn clear_needs_a_second_click_soon_after_the_first() {
        assert!(!clear_confirmed(None, 5_000));
        assert!(clear_confirmed(Some(5_000), 6_000));
        assert!(!clear_confirmed(Some(5_000), 5_000 + CLEAR_CONFIRM_MS + 1));
    }

    #[test]
    fn a_screenshot_and_its_copy_are_one_whichever_comes_first() {
        let mut p = Pairs::default();
        // The copy first (item 1 shows picture 7), then the file.
        assert!(!p.was_saved(1_000, || Some(7)));
        p.copied.push((1, 1_000));
        let of_item = |id: u64| (id == 1).then_some(7);
        assert!(p.was_copied(1_200, 7, of_item));
        // The same screen again: the first copy is used up.
        assert!(!p.was_copied(1_400, 7, of_item));
        p.saved.push((7, 1_400));
        assert!(p.was_saved(1_600, || Some(7)));
        assert!(!p.was_saved(1_700, || Some(7)));
    }

    #[test]
    fn an_older_or_another_picture_is_no_pair() {
        let mut p = Pairs::default();
        p.saved.push((7, 1_000));
        assert!(!p.was_saved(1_100, || Some(8)));
        assert!(!p.was_saved(1_000 + SAME_SHOT_MS + 1, || Some(7)));
        assert!(!p.was_saved(99_000, || panic!("nothing to compare with")));
    }

    #[test]
    fn ten_quick_screenshots_are_ten_items_even_when_most_copies_were_missed() {
        let mut p = Pairs::default();
        let mut items = 0;
        for shot in 0..10u64 {
            if !p.was_copied(shot * 100, shot, |_| None) {
                p.saved.push((shot, shot * 100));
                items += 1;
            }
        }
        // Only the last one was still on the clipboard when it was read.
        assert!(p.was_saved(1_100, || Some(9)));
        assert_eq!(items, 10);
    }

    #[test]
    fn link_host_strips_scheme_path_and_www() {
        assert_eq!(link_host("https://www.example.com/a/b?c"), "example.com");
        assert_eq!(link_host("http://x.y:8080"), "x.y:8080");
        assert_eq!(link_host("https://sub.site.io"), "sub.site.io");
    }

    #[test]
    #[ignore = "a picture for the README"]
    fn picture_clipboard() {
        use crate::ui::painter::shot;
        let now = now_unix_ms();
        let item = |id: u64, kind, text: &str, ago: i64, pinned| ClipItem { id, kind, text: Some(text.into()), files: Vec::new(), image_file: None, pinned, at_ms: now - ago * 60_000, private: false , app: None};
        let mut c = ClipPanel::new();
        c.store = ClipStore::new(50);
        c.store.items = vec![
            item(1, ClipKind::Text, "Bread, olive oil, tomatoes and two lemons for Friday", 1, false),
            ClipItem { text: None, image_file: Some("x".into()), ..item(2, ClipKind::Image, "", 6, false) },
            item(3, ClipKind::Link, "https://github.com/Rover1218/PixelPerch", 14, true),
            ClipItem { text: None, files: vec!["D:\\Trip\\Plan.pdf".into()], ..item(4, ClipKind::Files, "", 50, false) },
            item(5, ClipKind::Text, "The train leaves at 9:42 from platform 3", 200, false),
        ];
        shot::tab(PanelId::Clipboard, |p, area, hits| {
            c.thumbs.insert(2, shot::landscape(p, 320, 200, 1));
            c.draw(p, area, hits);
        });
        c.asking = true;
        shot::tab_as("clipboard-clear", PanelId::Clipboard, |p, area, hits| c.draw(p, area, hits));
        c.store = ClipStore::new(50);
        c.dirty = false;
    }
}
