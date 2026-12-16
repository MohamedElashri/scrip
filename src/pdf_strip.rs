use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};
use hlatex::service::PreviewPosition;
use tokio::task::JoinHandle;

use super::{Editor, EngineMessage, Pager};

const GAP: i32 = 16;
const MARGIN: i32 = 20;
const NEIGHBORS: usize = 2;
const MAX_SHEET_EDGE: f64 = 16_384.0;
const RETAINED_TEXTURE_BYTES: u64 = 48 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Zoom {
    Width,
    Page,
    Scale(f64),
}

impl Zoom {
    pub fn scale(self, page: (i32, i32), viewport: (i32, i32)) -> f64 {
        let fit = |available: i32, pixels: i32| {
            f64::from((available - 2 * MARGIN).max(64)) / f64::from(pixels.max(1))
        };
        match self {
            Self::Width => fit(viewport.0, page.0),
            Self::Page => fit(viewport.0, page.0).min(fit(viewport.1, page.1)),
            Self::Scale(scale) => scale,
        }
        .clamp(0.10, 4.0)
        .min(MAX_SHEET_EDGE / f64::from(page.0.max(page.1).max(1)))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sheet {
    top: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Copy)]
struct Anchor {
    page: usize,
    y: f64,
    screen: f64,
}

struct Layout {
    sheets: Vec<Sheet>,
    scale: f64,
    width: i32,
    height: i32,
}

impl Layout {
    fn new(sizes: &[(i32, i32)], scale: f64, viewport_height: i32) -> Self {
        let mut top = MARGIN;
        let mut width = 0;
        let sheets: Vec<_> = sizes
            .iter()
            .map(|&(w, h)| {
                let sheet = Sheet {
                    top,
                    width: (f64::from(w) * scale).round().max(1.0) as i32,
                    height: (f64::from(h) * scale).round().max(1.0) as i32,
                };
                top += sheet.height + GAP;
                width = width.max(sheet.width);
                sheet
            })
            .collect();
        let last = *sheets.last().expect("verified PDF has a page");
        Self {
            sheets,
            scale,
            width: width + 2 * MARGIN,
            height: (top - GAP + MARGIN).max(last.top - MARGIN + viewport_height),
        }
    }

    fn count(&self) -> usize {
        self.sheets.len()
    }

    fn page_at(&self, y: f64) -> usize {
        self.sheets
            .partition_point(|sheet| f64::from(sheet.top + sheet.height + GAP / 2) <= y)
            .min(self.count() - 1)
            + 1
    }

    fn nearby(&self, top: f64, height: f64) -> RangeInclusive<usize> {
        let visible = self.visible(top, height);
        visible.start().saturating_sub(NEIGHBORS).max(1)
            ..=(visible.end() + NEIGHBORS).min(self.count())
    }

    fn visible(&self, top: f64, height: f64) -> RangeInclusive<usize> {
        self.page_at(top)..=self.page_at(top + height)
    }

    fn anchor(&self, top: f64) -> Anchor {
        let page = self.page_at(top + f64::from(MARGIN));
        Anchor {
            page,
            y: (top - f64::from(self.sheets[page - 1].top)) / self.scale,
            screen: 0.0,
        }
    }

    fn offset(&self, anchor: Anchor) -> f64 {
        f64::from(self.sheets[anchor.page - 1].top) + anchor.y * self.scale - anchor.screen
    }

    fn left(&self, sheet: Sheet) -> f64 {
        f64::from(self.width - sheet.width) / 2.0
    }
}

fn trim_textures(
    textures: &mut BTreeMap<usize, gdk::Texture>,
    nearby: &RangeInclusive<usize>,
    current: usize,
) {
    let size = |texture: &gdk::Texture| 4 * texture.width() as u64 * texture.height() as u64;
    let mut bytes = textures.values().map(size).sum::<u64>();
    while bytes > RETAINED_TEXTURE_BYTES
        && let Some(number) = textures
            .keys()
            .copied()
            .filter(|number| !nearby.contains(number))
            .max_by_key(|number| number.abs_diff(current))
    {
        if let Some(texture) = textures.remove(&number) {
            bytes -= size(&texture);
        }
    }
}

struct Tile {
    body: gtk::Overlay,
    picture: gtk::Picture,
    placeholder: gtk::Label,
    marks: gtk::DrawingArea,
    bounds: Cell<Option<(Sheet, i32)>>,
}

impl Tile {
    fn new(editor: &Rc<Editor>, page: usize) -> Self {
        let body = gtk::Overlay::new();
        body.add_css_class("pdf-sheet");
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        picture.update_property(&[gtk::accessible::Property::Label(&format!(
            "PDF page {page}"
        ))]);
        // The layout determines the sheet size, independently of the raster's natural size.
        body.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));
        body.add_overlay(&picture);
        let placeholder = gtk::Label::new(Some(&format!("Page {page}")));
        placeholder.set_can_target(false);
        placeholder.add_css_class("dim-label");
        body.add_overlay(&placeholder);
        let marks = gtk::DrawingArea::new();
        marks.set_can_target(false);
        marks.set_visible(false);
        let weak = Rc::downgrade(editor);
        marks.set_draw_func(move |_, context, width, height| {
            if let Some(editor) = weak.upgrade() {
                editor.paint_marks(context, page, width, height);
            }
        });
        body.add_overlay(&marks);
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        let weak = Rc::downgrade(editor);
        click.connect_released(move |gesture, _, x, y| {
            if let Some(editor) = weak.upgrade() {
                if gesture
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                {
                    editor.locate_in_strip(page, x, y);
                } else {
                    editor.strip.scroll.grab_focus();
                    if editor.strip.failed.borrow_mut().remove(&page).is_some() {
                        editor.schedule_strip();
                    }
                }
            }
        });
        body.add_controller(click);
        Self {
            body,
            picture,
            placeholder,
            marks,
            bounds: Cell::default(),
        }
    }
}

pub(super) struct Strip {
    pub scroll: gtk::ScrolledWindow,
    canvas: gtk::Fixed,
    layout: RefCell<Option<Layout>>,
    sizes: RefCell<Vec<(i32, i32)>>,
    viewport: Cell<(i32, i32)>,
    tiles: RefCell<BTreeMap<usize, Tile>>,
    textures: RefCell<BTreeMap<usize, gdk::Texture>>,
    failed: RefCell<BTreeMap<usize, String>>,
    pending_scroll: Cell<Option<Anchor>>,
    positioned_at: Cell<Option<f64>>,
    update: RefCell<Option<glib::SourceId>>,
    worker: RefCell<Option<(usize, JoinHandle<()>)>>,
    serial: Cell<u64>,
}

impl Strip {
    pub fn new() -> Self {
        let canvas = gtk::Fixed::new();
        canvas.set_halign(gtk::Align::Center);
        canvas.set_valign(gtk::Align::Start);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&canvas)
            .focusable(true)
            .vexpand(true)
            .hexpand(true)
            .build();
        scroll.update_property(&[gtk::accessible::Property::Label("Continuous PDF preview")]);
        Self {
            scroll,
            canvas,
            layout: RefCell::default(),
            sizes: RefCell::default(),
            viewport: Cell::default(),
            tiles: RefCell::default(),
            textures: RefCell::default(),
            failed: RefCell::default(),
            pending_scroll: Cell::default(),
            positioned_at: Cell::default(),
            update: RefCell::default(),
            worker: RefCell::default(),
            serial: Cell::default(),
        }
    }

    pub fn reset(&self) {
        self.cancel();
        for tile in std::mem::take(&mut *self.tiles.borrow_mut()).into_values() {
            self.canvas.remove(&tile.body);
        }
        self.sizes.borrow_mut().clear();
        self.textures.borrow_mut().clear();
        self.failed.borrow_mut().clear();
        self.layout.take();
    }

    pub fn cancel(&self) {
        self.cancel_render();
        if let Some(id) = self.update.take() {
            id.remove();
        }
        self.pending_scroll.take();
        self.positioned_at.take();
    }

    pub fn cancel_render(&self) {
        self.serial.set(self.serial.get() + 1);
        if let Some((_, task)) = self.worker.take() {
            task.abort();
        }
    }

    pub fn current_texture(&self, page: usize) -> Option<gdk::Texture> {
        self.textures.borrow().get(&page).cloned()
    }

    pub fn serial(&self) -> u64 {
        self.serial.get()
    }

    pub fn scale(&self) -> Option<f64> {
        self.layout.borrow().as_ref().map(|layout| layout.scale)
    }

    #[cfg(test)]
    pub fn scroll_is_ready(&self) -> bool {
        let adjustment = self.scroll.vadjustment();
        self.pending_scroll.get().is_none()
            && adjustment.page_size() > 0.0
            && self
                .layout
                .borrow()
                .as_ref()
                .is_some_and(|layout| adjustment.upper() + 0.5 >= f64::from(layout.height))
    }

    pub fn clear_marks(&self) {
        for tile in self.tiles.borrow().values() {
            tile.marks.set_visible(false);
        }
    }
}

impl Drop for Strip {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Editor {
    pub(super) fn configure_strip(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.strip
            .scroll
            .vadjustment()
            .connect_value_changed(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.schedule_strip();
                }
            });
        for adjustment in [
            self.strip.scroll.hadjustment(),
            self.strip.scroll.vadjustment(),
        ] {
            let weak = Rc::downgrade(self);
            adjustment.connect_changed(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.schedule_strip();
                }
            });
        }
    }

    pub(super) fn strip_visible(&self) -> bool {
        self.paper.visible_child_name().as_deref() == Some("document")
    }

    pub(super) fn show_strip(
        self: &Rc<Self>,
        pager: Pager,
        raster_page: Option<usize>,
        texture: gdk::Texture,
    ) {
        let prior = self
            .strip
            .layout
            .borrow()
            .as_ref()
            .map(|layout| layout.anchor(self.strip.scroll.vadjustment().value()));
        self.strip.reset();
        self.strip
            .sizes
            .replace(vec![(texture.width(), texture.height()); pager.count]);
        if let Some(page) = raster_page {
            self.strip.textures.borrow_mut().insert(page, texture);
        }
        self.paper.set_visible_child_name("document");
        self.strip.pending_scroll.set(Some(
            prior
                .filter(|anchor| anchor.page == pager.page)
                .unwrap_or(Anchor {
                    page: pager.page,
                    y: 0.0,
                    screen: f64::from(MARGIN),
                }),
        ));
        self.reflow_strip();
        self.schedule_strip();
    }

    pub(super) fn jump_in_strip(self: &Rc<Self>, page: usize, y: Option<f64>) {
        self.strip.failed.borrow_mut().remove(&page);
        self.strip.pending_scroll.set(Some(Anchor {
            page,
            y: y.unwrap_or_default(),
            screen: y.map_or(f64::from(MARGIN), |_| {
                self.strip.scroll.vadjustment().page_size() / 2.0
            }),
        }));
        self.schedule_strip();
    }

    pub(super) fn schedule_strip(self: &Rc<Self>) {
        if !self.strip_visible()
            || self.pager.get().is_none()
            || self.strip.update.borrow().is_some()
        {
            return;
        }
        let weak = Rc::downgrade(self);
        self.strip
            .update
            .replace(Some(glib::idle_add_local_once(move || {
                if let Some(editor) = weak.upgrade() {
                    editor.strip.update.take();
                    editor.update_strip();
                }
            })));
    }

    pub(super) fn reflow_strip(&self) {
        if self.strip.sizes.borrow().is_empty() {
            return;
        }
        let scroll = &self.strip.scroll;
        let adjustment = scroll.vadjustment();
        let allocation = |size: f64, fallback: i32| {
            if size > 0.0 { size as i32 } else { fallback }
        };
        let viewport = (
            allocation(scroll.hadjustment().page_size(), scroll.width()),
            allocation(adjustment.page_size(), scroll.height()),
        );
        self.strip.viewport.set(viewport);
        let sizes = self.strip.sizes.borrow();
        let extent = sizes.iter().fold((1, 1), |(w, h), &(width, height)| {
            (w.max(width), h.max(height))
        });
        let scale = self.zoom.get().scale(extent, viewport);
        if self.strip.pending_scroll.get().is_none()
            && let Some(old) = self.strip.layout.borrow().as_ref()
        {
            self.strip
                .pending_scroll
                .set(Some(old.anchor(adjustment.value())));
        }
        let layout = Layout::new(&sizes, scale, viewport.1);
        self.zoom_button
            .set_label(&format!("{:.0}%", scale * 100.0));
        self.strip
            .canvas
            .set_size_request(layout.width, layout.height);
        self.strip.layout.replace(Some(layout));
    }

    fn update_strip(self: &Rc<Self>) {
        let Some(pager) = self.pager.get().filter(|_| self.strip_visible()) else {
            return;
        };
        let strip = &self.strip;
        let adj = strip.scroll.vadjustment();
        if strip.viewport.get()
            != (
                strip.scroll.hadjustment().page_size() as i32,
                adj.page_size() as i32,
            )
            && adj.page_size() > 0.0
        {
            self.reflow_strip();
        }
        let layout = strip.layout.borrow();
        let Some(layout) = layout.as_ref() else {
            return;
        };
        let pending = strip.pending_scroll.get();
        if let Some(anchor) = pending {
            let target = layout.offset(anchor).max(0.0);
            if adj.page_size() <= 0.0 || adj.upper() + 0.5 < f64::from(layout.height) {
                return;
            }
            strip.pending_scroll.take();
            adj.set_value(target);
            strip.positioned_at.set(Some(adj.value()));
        }
        let top = adj.value();
        let height = adj.page_size();
        let page = if let Some(anchor) = pending {
            anchor.page
        } else if strip
            .positioned_at
            .get()
            .is_some_and(|previous| (previous - top).abs() < 0.5)
        {
            pager.page
        } else {
            strip.positioned_at.take();
            layout.page_at(top + height * 0.5)
        };
        if pager.page != page {
            self.pager.set(Some(Pager { page, ..pager }));
            self.update_pager();
            if !pager.draft {
                self.schedule_position();
            }
        }
        let nearby = layout.nearby(top, height);
        let visible = layout.visible(top, height);
        let mut textures = strip.textures.borrow_mut();
        let mut failed = strip.failed.borrow_mut();
        let missing = |number| !textures.contains_key(&number) && !failed.contains_key(&number);
        let missing_visible = visible.clone().any(missing);
        if strip.worker.borrow().as_ref().is_some_and(|(page, _)| {
            !nearby.contains(page) || (missing_visible && !visible.contains(page))
        }) {
            strip.cancel_render();
        }
        let mut tiles = strip.tiles.borrow_mut();
        tiles.retain(|number, tile| {
            if nearby.contains(number) {
                return true;
            }
            strip.canvas.remove(&tile.body);
            false
        });
        trim_textures(&mut textures, &nearby, page);
        failed.retain(|number, _| nearby.contains(number));
        let marks = self.marks.borrow();
        for number in nearby.clone() {
            let sheet = layout.sheets[number - 1];
            let tile = tiles.entry(number).or_insert_with(|| {
                let tile = Tile::new(self, number);
                strip.canvas.put(&tile.body, 0.0, 0.0);
                tile
            });
            let left = layout.left(sheet) as i32;
            if tile.bounds.replace(Some((sheet, left))) != Some((sheet, left)) {
                tile.body.set_size_request(sheet.width, sheet.height);
                strip
                    .canvas
                    .move_(&tile.body, f64::from(left), f64::from(sheet.top));
            }
            if let Some(texture) = textures.get(&number) {
                if tile.picture.paintable().as_ref() != Some(texture.upcast_ref()) {
                    tile.picture.set_paintable(Some(texture));
                }
                tile.body.set_tooltip_text(None);
                tile.placeholder.set_visible(false);
                if number == page && !pager.draft {
                    self.last_verified
                        .replace(Some((number, texture.clone().upcast())));
                }
            } else {
                if let Some(message) = failed.get(&number) {
                    tile.placeholder
                        .set_text(&format!("Could not render page {number} · Click to retry"));
                    tile.body.set_tooltip_text(Some(message));
                } else {
                    tile.placeholder
                        .set_text(&format!("Loading page {number}…"));
                    tile.body.set_tooltip_text(None);
                }
                tile.placeholder.set_visible(true);
            }
            let highlighted = textures.contains_key(&number)
                && marks.as_ref().is_some_and(|marks| marks.has_page(number));
            tile.marks.set_visible(highlighted);
            if highlighted {
                tile.marks.queue_draw();
            }
        }
        if !self.source_lookup_pending.get()
            && strip.worker.borrow().is_none()
            && let Some(next) = nearby
                .filter(|n| !textures.contains_key(n) && !failed.contains_key(n))
                .min_by_key(|n| (!visible.contains(n), n.abs_diff(page)))
        {
            self.request_strip_page(pager, next);
        }
    }

    fn request_strip_page(&self, pager: Pager, page: usize) {
        let Some(project) = self.workspace.borrow().project.clone() else {
            return;
        };
        let engine = self.active_connection();
        let generation = self.generation.get();
        let serial = self.strip.serial();
        let events = self.events.clone();
        let task = self.runtime.spawn(async move {
            let bytes = engine
                .page_raster(
                    &pager.scope.project(&project),
                    pager.revision,
                    pager.snapshot,
                    page,
                    pager.draft,
                )
                .await;
            let _ = events.send(EngineMessage::StripPage(generation, serial, page, bytes));
        });
        self.strip.worker.replace(Some((page, task)));
    }

    pub(super) fn strip_page(self: &Rc<Self>, page: usize, response: Result<glib::Bytes, String>) {
        self.strip.worker.take();
        if !self.strip_visible() || self.pager.get().is_none() {
            return;
        }
        match response
            .and_then(|bytes| gdk::Texture::from_bytes(&bytes).map_err(|error| error.to_string()))
        {
            Ok(texture) => {
                let size = (texture.width(), texture.height());
                let changed = {
                    let mut sizes = self.strip.sizes.borrow_mut();
                    std::mem::replace(&mut sizes[page - 1], size) != size
                };
                self.strip.textures.borrow_mut().insert(page, texture);
                if changed {
                    self.reflow_strip();
                }
            }
            Err(message) => {
                self.strip.failed.borrow_mut().insert(page, message);
            }
        }
        self.schedule_strip();
    }

    fn locate_in_strip(&self, page: usize, x: f64, y: f64) {
        let (Some(pager), Some(texture)) = (
            self.pager.get().filter(|pager| !pager.draft),
            self.strip.current_texture(page),
        ) else {
            return;
        };
        let Some(project) = self.workspace.borrow().project.clone() else {
            return;
        };
        let tiles = self.strip.tiles.borrow();
        let Some(tile) = tiles.get(&page) else { return };
        let Some((x, y)) = super::page_position(&tile.picture, texture.upcast_ref(), x, y) else {
            return;
        };
        let position = PreviewPosition {
            revision: pager.revision,
            snapshot: pager.snapshot,
            page,
            x,
            y,
        };
        self.lookup_source(&pager.scope.project(&project), pager, position, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locates_pages_and_preserves_a_scroll_anchor_across_zoom() {
        let sizes = vec![(800, 1200), (1200, 800), (400, 400)];
        let layout = Layout::new(&sizes, 0.5, 800);
        assert_eq!(layout.page_at(710.0), 2);
        let anchor = layout.anchor(700.0);
        let zoomed = Layout::new(&sizes, 1.0, 800);
        assert_eq!(zoomed.page_at(zoomed.offset(anchor) + 20.0), 2);
        assert_eq!(
            zoomed.offset(anchor) - f64::from(zoomed.sheets[1].top),
            anchor.y
        );
        assert!(zoomed.height >= zoomed.sheets[2].top + 780);
        assert_eq!(
            Layout::new(&vec![(800, 1200); 209], 0.5, 800)
                .nearby(68_000.0, 800.0)
                .count(),
            6
        );
    }

    #[test]
    fn caps_extreme_page_dimensions_in_long_documents() {
        let size = (24, 500_000);
        let scale = Zoom::Scale(4.0).scale(size, (900, 600));
        let layout = Layout::new(&vec![size; 10_000], scale, 600);
        assert_eq!(layout.sheets[0].height, MAX_SHEET_EDGE as i32);
        assert_eq!(layout.page_at(f64::from(layout.height)), 10_000);
    }
}
