use super::{parse_page, Raster, RasterSize};
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use helix_view::editor::PreviewLayout;
use resvg::{tiny_skia as sk, usvg};
use std::{
    collections::VecDeque,
    sync::{Arc, OnceLock},
};

struct Page {
    svg: Vec<u8>,
    points: usvg::Size,
    tree: OnceLock<usvg::Tree>,
    regions: OnceLock<Vec<Region>>,
}

impl Page {
    fn new(svg: Vec<u8>) -> Result<Self> {
        // Tinymist exports physical dimensions in pt. Read just the opening
        // tag to lay out the strip; parsing glyph paths waits until visible.
        let mut width = None;
        let mut height = None;
        for token in xmlparser::Tokenizer::from(std::str::from_utf8(&svg)?) {
            match token? {
                xmlparser::Token::Attribute { local, value, .. } => {
                    let pt = || value.as_str().strip_suffix("pt")?.parse::<f32>().ok();
                    match local.as_str() {
                        "width" => width = pt(),
                        "height" => height = pt(),
                        _ => (),
                    }
                }
                xmlparser::Token::ElementEnd { .. } => break,
                _ => (),
            }
        }
        let tree = OnceLock::new();
        let points = if let Some(size) = width
            .zip(height)
            .and_then(|(w, h)| usvg::Size::from_wh(w, h))
        {
            size
        } else {
            let parsed = parse_page(&svg)?;
            let px = parsed.size();
            let _ = tree.set(parsed);
            usvg::Size::from_wh(px.width() * 0.75, px.height() * 0.75)
                .context("Invalid SVG page size")?
        };
        Ok(Self {
            svg,
            points,
            tree,
            regions: OnceLock::new(),
        })
    }

    fn tree(&self) -> Result<&usvg::Tree> {
        if self.tree.get().is_none() {
            let _ = self.tree.set(parse_page(&self.svg)?);
        }
        Ok(self.tree.get().unwrap())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Hit {
    pub page: usize,
    rect: sk::Rect,
    target: (f32, f32),
}
impl Hit {
    pub fn point(self) -> (f32, f32) {
        self.target
    }
    pub fn area(self) -> (usize, sk::Rect) {
        (self.page, self.rect)
    }
}

struct Region {
    bounds: sk::Rect,
    ink: Vec<sk::Rect>,
    paint_order: usize,
    max_bottom: f32,
}

fn hit_regions(tree: &usvg::Tree, points: usvg::Size) -> Vec<Region> {
    // Typst SVG text is made of glyph outlines, not <text> nodes. Group
    // adjacent outlines on a baseline, keeping the individual boxes to aim
    // the source lookup at ink rather than at inter-word whitespace.
    fn visit(group: &usvg::Group, scale: f32, points: usvg::Size, out: &mut Vec<Region>) {
        for node in group.children() {
            if let usvg::Node::Group(g) = node {
                visit(g, scale, points, out);
                continue;
            }
            let b = node.abs_bounding_box();
            let Some(rect) = sk::Rect::from_xywh(
                b.x() * scale,
                b.y() * scale,
                b.width() * scale,
                b.height() * scale,
            ) else {
                continue;
            };
            if rect.width() >= points.width() - 0.01 && rect.height() >= points.height() - 0.01 {
                continue;
            }
            if matches!(node, usvg::Node::Path(_)) {
                if let Some(word) = out.last_mut() {
                    let prev = *word.ink.last().unwrap();
                    let h = prev.height().max(rect.height());
                    let gap = rect.left() - prev.right();
                    if (-0.3 * h..0.24 * h).contains(&gap)
                        && rect.width() < 2. * h
                        && prev.width() < 2. * h
                        && rect.top() < word.bounds.bottom()
                        && rect.bottom() > word.bounds.top()
                    {
                        let w = word.bounds;
                        if let Some(joined) = sk::Rect::from_ltrb(
                            w.left().min(rect.left()),
                            w.top().min(rect.top()),
                            w.right().max(rect.right()),
                            w.bottom().max(rect.bottom()),
                        ) {
                            word.bounds = joined;
                            word.ink.push(rect);
                            continue;
                        }
                    }
                }
            }
            out.push(Region {
                bounds: rect,
                ink: vec![rect],
                paint_order: out.len(),
                max_bottom: 0.,
            });
        }
    }
    let mut regions = Vec::new();
    visit(
        tree.root(),
        points.width() / tree.size().width(),
        points,
        &mut regions,
    );
    regions.sort_unstable_by(|a, b| a.bounds.top().total_cmp(&b.bounds.top()));
    let mut bottom = f32::NEG_INFINITY;
    for r in &mut regions {
        bottom = bottom.max(r.bounds.bottom());
        r.max_bottom = bottom;
    }
    regions
}

pub(super) struct Book(Vec<Arc<Page>>);

impl Book {
    pub fn update(pages: Vec<String>, previous: Option<&Arc<Self>>) -> Result<Arc<Self>> {
        anyhow::ensure!(!pages.is_empty(), "Tinymist returned an empty document");
        let mut changed = previous.is_none_or(|p| p.0.len() != pages.len());
        let pages = pages
            .into_iter()
            .enumerate()
            .map(|(i, data)| {
                let svg = STANDARD.decode(data)?;
                if let Some(page) = previous.and_then(|p| p.0.get(i)).filter(|p| p.svg == svg) {
                    return Ok(page.clone());
                }
                changed = true;
                Page::new(svg).map(Arc::new)
            })
            .collect::<Result<Vec<_>>>()?;
        if !changed {
            return Ok(Arc::clone(previous.unwrap()));
        }
        Ok(Arc::new(Self(pages)))
    }
}

#[derive(Default)]
pub(super) struct Camera {
    pub mode: PreviewLayout,
    pub zoom: i8,
    pub x: f32,
    pub y: f32,
}

impl Camera {
    pub fn factor(&self) -> f32 {
        1.25_f32.powi(i32::from(self.zoom))
    }

    pub fn paper_width(&self, size: RasterSize) -> Option<u32> {
        (self.mode == PreviewLayout::Reading).then(|| {
            // At 100%, about one line of default 11pt type per terminal row.
            let w = f32::from(size.cols) * f32::from(size.cell.0) / f32::from(size.cell.1) * 14.;
            ((w / self.factor()).round() as u32).max(36)
        })
    }
}

struct PlacedPage {
    top: f32,
    width: f32,
    height: f32,
    px_per_pt: f32,
}

pub(super) struct Strip {
    book: Arc<Book>,
    pages: Vec<PlacedPage>,
    pub size: RasterSize,
    mode: PreviewLayout,
    zoom: i8,
    width: f32,
    height: f32,
    gap: f32,
    pub max_x: f32,
    pub max_y: f32,
    bands: parking_lot::Mutex<BandCache>,
}

// Scale and cell metrics are fixed for the lifetime of a Strip. A page
// only needs new pixels when scrolling exposes a band we haven't seen.
const BAND_HEIGHT: u32 = 256;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
#[derive(Clone, Copy, PartialEq)]
struct BandKey {
    page: usize,
    left: u32,
    top: u32,
    width: u32,
}
#[derive(Default)]
struct BandCache {
    entries: VecDeque<(BandKey, Arc<sk::Pixmap>)>,
    bytes: usize,
}

impl BandCache {
    fn get(&mut self, key: BandKey) -> Option<Arc<sk::Pixmap>> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        let entry = self.entries.remove(i)?;
        let pixels = entry.1.clone();
        self.entries.push_front(entry);
        Some(pixels)
    }
    fn insert(&mut self, key: BandKey, pixels: Arc<sk::Pixmap>) {
        self.bytes += pixels.data().len();
        self.entries.push_front((key, pixels));
        while self.bytes > CACHE_BYTES || self.entries.len() > 128 {
            self.bytes -= self.entries.pop_back().unwrap().1.data().len();
        }
    }
}

impl Strip {
    pub fn new(book: Arc<Book>, size: RasterSize, cam: &Camera) -> Self {
        let width = f32::from(size.cols) * f32::from(size.cell.0);
        let height = f32::from(size.rows) * f32::from(size.cell.1);
        let gap = f32::from(size.cell.1) * 0.6;
        let mut top = 0.;
        let mut max_width = width;
        let pages = book
            .0
            .iter()
            .map(|p| {
                let fit_width = width / p.points.width();
                let px_per_pt = match cam.mode {
                    PreviewLayout::Reading => fit_width,
                    PreviewLayout::FitWidth => fit_width * cam.factor(),
                    PreviewLayout::FitPage => {
                        fit_width.min(height / p.points.height()) * cam.factor()
                    }
                };
                let page = PlacedPage {
                    top,
                    width: p.points.width() * px_per_pt,
                    height: p.points.height() * px_per_pt,
                    px_per_pt,
                };
                top += page.height + gap;
                max_width = max_width.max(page.width);
                page
            })
            .collect();
        Self {
            book,
            pages,
            size,
            mode: cam.mode,
            zoom: cam.zoom,
            width,
            height,
            gap,
            max_x: (max_width - width).max(0.),
            max_y: (top - gap - height).max(0.),
            bands: Default::default(),
        }
    }

    pub fn matches(&self, size: RasterSize, camera: &Camera) -> bool {
        self.size == size && self.mode == camera.mode && self.zoom == camera.zoom
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }
    pub fn center(&self) -> (f32, f32) {
        (self.width / 2., self.height / 2.)
    }
    pub fn page_at(&self, y: f32) -> usize {
        self.pages
            .partition_point(|p| p.top + p.height + self.gap / 2. <= y)
            .min(self.len() - 1)
    }
    pub fn page_top(&self, i: usize) -> f32 {
        self.pages[i].top.min(self.max_y)
    }
    pub fn follow(&self, i: usize, y_pt: f32) -> Option<f32> {
        let page = self.pages.get(i)?;
        Some(
            (page.top + (y_pt * page.px_per_pt).clamp(0., page.height) - self.height / 2.)
                .clamp(0., self.max_y),
        )
    }

    fn left(&self, p: &PlacedPage, x: f32) -> f32 {
        if p.width <= self.width {
            (self.width - p.width) / 2.
        } else {
            -x.min(p.width - self.width)
        }
    }

    pub fn anchor(&self, cam: &Camera, pos: (f32, f32)) -> (usize, f32, f32) {
        let y = cam.y + pos.1;
        let i = self.page_at(y);
        let p = &self.pages[i];
        (
            i,
            (pos.0 - self.left(p, cam.x)) / p.width,
            (y - p.top) / p.height,
        )
    }
    pub fn restore(&self, cam: &mut Camera, pos: (f32, f32), (i, x, y): (usize, f32, f32)) {
        let p = &self.pages[i.min(self.len() - 1)];
        cam.y = (p.top + y * p.height - pos.1).clamp(0., self.max_y);
        cam.x = (p.width * x - pos.0).clamp(0., self.max_x);
    }

    pub fn hit(&self, x: f32, y: f32, pos: (f32, f32)) -> Option<Hit> {
        let i = self.page_at(y + pos.1);
        let p = &self.pages[i];
        let px = (pos.0 - self.left(p, x)) / p.px_per_pt;
        let py = (y + pos.1 - p.top) / p.px_per_pt;
        let page = &self.book.0[i];
        if px < 0. || py < 0. || px >= page.points.width() || py >= page.points.height() {
            return None;
        }
        let tol = (
            f32::from(self.size.cell.0) / 2. / p.px_per_pt,
            f32::from(self.size.cell.1) / 2. / p.px_per_pt,
        );
        let mut best = None;
        let mut distance = f32::INFINITY;
        let mut order = 0;
        let regions = page.regions.get()?;
        let end = regions.partition_point(|r| r.bounds.top() <= py + tol.1);
        let start = regions[..end].partition_point(|r| r.max_bottom < py - tol.1);
        for region in &regions[start..end] {
            let b = region.bounds;
            if px < b.left() - tol.0
                || px > b.right() + tol.0
                || py < b.top() - tol.1
                || py > b.bottom() + tol.1
            {
                continue;
            }
            for r in &region.ink {
                let dx = px.clamp(r.left(), r.right()) - px;
                let dy = py.clamp(r.top(), r.bottom()) - py;
                let d = (dx / tol.0).powi(2) + (dy / tol.1).powi(2);
                if d <= 1. && (d < distance || (d == distance && region.paint_order > order)) {
                    // Use the nearest ink's interior for a stable hit even on
                    // small characters that occupy only a fraction of a cell.
                    best = Some(Hit {
                        page: i,
                        rect: b,
                        target: ((r.left() + r.right()) / 2., (r.top() + r.bottom()) / 2.),
                    });
                    distance = d;
                    order = region.paint_order;
                }
            }
        }
        best
    }

    pub fn render(&self, x: f32, y: f32, hover: Option<Hit>) -> Result<Raster> {
        // The output and scratch surfaces are never taller than the pane,
        // including for an auto-height reading page thousands of lines long.
        let d = (4096. / self.width.max(self.height)).min(1.);
        let mut bitmap = sk::Pixmap::new(
            (d * self.width).round().max(1.) as u32,
            (d * self.height).round().max(1.) as u32,
        )
        .context("Invalid preview viewport")?;
        let mut rule = sk::Paint::default();
        rule.set_color_rgba8(128, 128, 128, 170);
        let start = self
            .pages
            .partition_point(|p| p.top + p.height + self.gap <= y);
        for (idx, p) in self.pages.iter().enumerate().skip(start) {
            if p.top >= y + self.height {
                break;
            }
            let left = self.left(p, x);
            let top = p.top - y;
            let x0 = (left.max(0.) * d).round() as i32;
            let y0 = (top.max(0.) * d).round() as i32;
            let x1 = ((left + p.width).min(self.width) * d).round() as i32;
            let y1 = ((top + p.height).min(self.height) * d).round() as i32;
            if x1 > x0 && y1 > y0 {
                let width = (x1 - x0) as u32;
                let page_top = (top * d).round() as i64;
                let mut dest = y0;
                while dest < y1 {
                    let source = (i64::from(dest) - page_top) as u32;
                    let row = source % BAND_HEIGHT;
                    let key = BandKey {
                        page: idx,
                        left: (x0 as f32 - left * d).round() as u32,
                        top: source - row,
                        width,
                    };
                    let band = self.band(key, d)?;
                    let n = (BAND_HEIGHT - row).min((y1 - dest) as u32);
                    let stride = bitmap.width() as usize * 4;
                    let len = width as usize * 4;
                    for i in 0..n as usize {
                        let off = (dest as usize + i) * stride + x0 as usize * 4;
                        let src = (row as usize + i) * len;
                        bitmap.data_mut()[off..off + len]
                            .copy_from_slice(&band.data()[src..src + len]);
                    }
                    dest += n as i32;
                }
                if let Some(hit) = hover.filter(|h| h.page == idx) {
                    let r = hit.rect;
                    if let Some(rect) = sk::Rect::from_xywh(
                        (left + r.x() * p.px_per_pt) * d,
                        (top + r.y() * p.px_per_pt) * d,
                        r.width() * p.px_per_pt * d,
                        r.height() * p.px_per_pt * d,
                    ) {
                        let mut paint = sk::Paint::default();
                        paint.set_color_rgba8(80, 150, 255, 110);
                        bitmap.fill_rect(rect, &paint, sk::Transform::identity(), None);
                    }
                }
            }
            if idx + 1 < self.len() {
                let boundary = ((top + p.height + self.gap / 2.) * d).round();
                if let Some(rect) = sk::Rect::from_xywh(0., boundary, self.width * d, 1.) {
                    bitmap.fill_rect(rect, &rule, sk::Transform::identity(), None);
                }
            }
        }
        Ok(Raster {
            png: encode_frame(bitmap)?.into(),
            cols: self.size.cols,
            rows: self.size.rows,
        })
    }

    fn band(&self, key: BandKey, d: f32) -> Result<Arc<sk::Pixmap>> {
        if let Some(band) = self.bands.lock().get(key) {
            return Ok(band);
        }
        let page = &self.book.0[key.page];
        let tree = page.tree()?;
        page.regions.get_or_init(|| hit_regions(tree, page.points));
        let scale = self.pages[key.page].width / tree.size().width() * d;
        let mut pixels =
            sk::Pixmap::new(key.width, BAND_HEIGHT).context("Invalid preview band dimensions")?;
        let tx =
            sk::Transform::from_row(scale, 0., 0., scale, -(key.left as f32), -(key.top as f32));
        // resvg::render visits every glyph, including thousands of off-screen
        // paths on a single auto-height page. Cull in SVG canvas coordinates;
        // keep isolation/clip/filter groups intact so their effects compose.
        let clip = sk::Rect::from_xywh(
            (key.left as f32 - 2.) / scale,
            (key.top as f32 - 2.) / scale,
            (key.width as f32 + 4.) / scale,
            (BAND_HEIGHT as f32 + 4.) / scale,
        )
        .context("Invalid band bounds")?;
        if !render_children(tree.root(), clip, tx, &mut pixels.as_mut()) {
            resvg::render(tree, tx, &mut pixels.as_mut());
        }
        let pixels = Arc::new(pixels);
        self.bands.lock().insert(key, pixels.clone());
        Ok(pixels)
    }
}

fn encode_frame(bitmap: sk::Pixmap) -> Result<Vec<u8>> {
    let (w, h) = (bitmap.width(), bitmap.height());
    let mut rgba = bitmap.take();
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for c in &mut pixel[..3] {
                *c = ((u32::from(*c) * 255 + alpha / 2) / alpha) as u8;
            }
        }
    }
    // Use a dictionary across rows: fast Huffman-only PNGs are expensive
    // to send over a terminal, especially for repeated glyphs on a flat page.
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_filter(png::FilterType::NoFilter);
    encoder.set_compression(png::Compression::Default);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(data)
}

// Returns false *before drawing anything* if this group must be painted by
// resvg itself (e.g. a horizontal stroked path with no fill bounds).
fn render_children(
    group: &usvg::Group,
    clip: sk::Rect,
    tx: sk::Transform,
    pixels: &mut sk::PixmapMut<'_>,
) -> bool {
    if group.should_isolate()
        || group
            .children()
            .iter()
            .any(|n| n.abs_layer_bounding_box().is_none())
    {
        return false;
    }
    let parent = tx.pre_concat(group.abs_transform());
    for node in group.children() {
        let bbox = node.abs_layer_bounding_box().unwrap();
        let bounds = match node {
            usvg::Node::Group(_) => bbox.to_rect(),
            _ => node.abs_stroke_bounding_box(),
        };
        let Some(visible) = bounds.intersect(&clip) else {
            continue;
        };
        if let usvg::Node::Group(g) = node {
            if visible != bounds && render_children(g, clip, tx, pixels) {
                continue;
            }
        }
        // render_node renders relative to the node's absolute layer bounds.
        resvg::render_node(node, parent.pre_translate(bbox.x(), bbox.y()), pixels);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewport() -> RasterSize {
        RasterSize {
            cols: 10,
            rows: 10,
            cell: (10, 10),
        }
    }
    fn two_pages() -> Arc<Book> {
        let pages=["red","blue"].map(|color| STANDARD.encode(format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width="100pt" height="100pt">
            <rect width="100" height="100" fill="{color}"/>
            <rect x="10" y="10" width="30" height="15" fill="green"/>
        </svg>"#)));
        Book::update(pages.into(), None).unwrap()
    }

    #[test]
    fn partial_pages_separator_and_hover_share_one_coordinate_system() {
        for mode in [
            PreviewLayout::Reading,
            PreviewLayout::FitPage,
            PreviewLayout::FitWidth,
        ] {
            let strip = Strip::new(
                two_pages(),
                viewport(),
                &Camera {
                    mode,
                    ..Default::default()
                },
            );
            let y = strip.page_top(0) + 53.;
            let raster = strip.render(0., y, None).unwrap();
            let px = sk::Pixmap::decode_png(&raster.png).unwrap();
            assert_eq!(px.pixel(5, 0).unwrap().red(), 255);
            assert_eq!(px.pixel(5, 99).unwrap().blue(), 255);
            assert_eq!(px.pixel(5, 49).unwrap().alpha(), 0);
            assert_ne!(px.pixel(5, 50).unwrap().alpha(), 0);
            assert!(strip.hit(0., y, (25., 50.)).is_none()); // separator
            assert!(strip.hit(0., y, (75., 80.)).is_none()); // paper
            let hit = strip.hit(0., y, (25., 70.)).unwrap();
            assert_eq!(hit.page, 1);
            let (x_pt, y_pt) = hit.point();
            assert!((x_pt - 25.).abs() < 0.01 && (y_pt - 17.5).abs() < 0.01);
            let hover = strip.render(0., y, Some(hit)).unwrap();
            let hover = sk::Pixmap::decode_png(&hover.png).unwrap();
            assert_ne!(hover.pixel(25, 70), px.pixel(25, 70));
            assert_eq!(hover.pixel(5, 99), px.pixel(5, 99));
        }
    }

    #[test]
    fn reading_zoom_changes_paper_width_and_retains_fit_width() {
        let mut camera = Camera::default();
        let size = viewport();
        let width = camera.paper_width(size).unwrap();
        camera.zoom = 1;
        assert!(camera.paper_width(size).unwrap() < width);
        let strip = Strip::new(two_pages(), size, &camera);
        assert_eq!(strip.max_x, 0.);
        assert_eq!(strip.pages[1].width, strip.width);
        assert_eq!(strip.pages[0].top, 0.);
        assert_eq!(strip.follow(0, 0.), Some(0.));
        let last = &strip.pages[1];
        assert_eq!(strip.max_y + strip.height, last.top + last.height);
        assert_eq!(strip.follow(1, 100.), Some(strip.max_y));
    }

    #[test]
    fn zoom_in_paginated_layout_preserves_point_under_pointer() {
        let book = two_pages();
        let mut cam = Camera {
            mode: PreviewLayout::FitWidth,
            y: 65.,
            ..Default::default()
        };
        let pos = (20., 66.);
        let old = Strip::new(book.clone(), viewport(), &cam);
        let anchor = old.anchor(&cam, pos);
        cam.zoom += 1;
        let new = Strip::new(book, viewport(), &cam);
        new.restore(&mut cam, pos, anchor);
        let (page, x, y) = new.anchor(&cam, pos);
        assert_eq!(page, anchor.0);
        assert!((x - anchor.1).abs() < 0.001 && (y - anchor.2).abs() < 0.001);
    }

    #[test]
    fn short_document_cannot_scroll_at_either_edge() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100pt" height="40pt"/>"#;
        let book = Book::update(vec![STANDARD.encode(svg)], None).unwrap();
        let strip = Strip::new(book, viewport(), &Camera::default());
        assert_eq!((strip.pages[0].top, strip.max_y), (0., 0.));
        assert_eq!(strip.follow(0, 0.), Some(0.));
        assert_eq!(strip.follow(0, 40.), Some(0.));
    }

    #[test]
    fn scrolled_bands_match_full_svg_with_transforms_and_isolated_layers() {
        let svg=br#"<svg xmlns="http://www.w3.org/2000/svg" width="120pt" height="1400pt" viewBox="0 0 120 1400">
        <defs><clipPath id="clip"><rect width="68" height="95"/></clipPath></defs>
        <g transform="translate(7,10)">
            <rect width="80" height="1370" fill="pink"/>
            <g transform="translate(10,225) rotate(5)" opacity="0.8" clip-path="url(#clip)">
                <circle cx="24" cy="40" r="30" fill="navy"/>
                <path d="M0 30h100" stroke="gold" stroke-width="5"/>
            </g>
            <g transform="translate(3,200)"><path d="M0 40h88" stroke="black" stroke-width="3"/></g>
        </g></svg>"#;
        let tree = parse_page(svg).unwrap();
        let book = Book::update(vec![STANDARD.encode(svg)], None).unwrap();
        let size = RasterSize {
            cols: 12,
            ..viewport()
        };
        let strip = Strip::new(book, size, &Camera::default());
        for y in [211., 235., 210.] {
            let result = strip.render(0., y, None).unwrap();
            let actual = sk::Pixmap::decode_png(&result.png).unwrap();
            let mut expected = sk::Pixmap::new(120, 100).unwrap();
            let scale = 120. / tree.size().width();
            resvg::render(
                &tree,
                sk::Transform::from_row(scale, 0., 0., scale, 0., -y),
                &mut expected.as_mut(),
            );
            for (a, b) in actual.data().iter().zip(expected.data()) {
                assert!(
                    a.abs_diff(*b) <= 1,
                    "viewport differs from SVG at offset {y}"
                );
            }
        }
    }
}
