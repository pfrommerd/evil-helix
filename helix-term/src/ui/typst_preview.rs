mod follow;
mod tinymist;
mod viewport;

use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{anyhow, Context, Result};
use helix_view::{
    editor::{PreviewColors, PreviewLayout},
    graphics::{Color, Rect},
    input::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    DocumentId, Editor,
};
use resvg::usvg;
use tokio::sync::oneshot;
use tui::{backend::ImagePlacement, buffer::Buffer};
use viewport::{Book, Camera, Hit, Strip};

#[derive(Clone, Copy, PartialEq, Eq)]
struct RasterSize {
    cols: u16,
    rows: u16,
    cell: (u16, u16),
}

struct Raster {
    png: Arc<[u8]>,
    cols: u16,
    rows: u16,
}

fn parse_page(svg: &[u8]) -> Result<usvg::Tree> {
    let mut options = usvg::Options::default();
    // Typst embeds assets. Do not load paths from included SVG artwork
    // relative to the editor's working directory.
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    Ok(usvg::Tree::from_data(svg, &options)?)
}

struct Task<T> {
    result: oneshot::Receiver<Result<T>>,
    task: tokio::task::JoinHandle<()>,
}

impl<T: Send + 'static> Task<T> {
    fn new(work: impl Future<Output = Result<T>> + Send + 'static) -> Self {
        let (send, result) = oneshot::channel();
        let task = tokio::spawn(async move {
            let value = work.await;
            if !send.is_closed() {
                // The job callback renders a frame as soon as the result is
                // delivered. Raster jobs are already limited to one in flight;
                // don't add the generic 33ms background redraw debounce.
                crate::job::dispatch(move |_, _| {
                    let _ = send.send(value);
                })
                .await;
            }
        });
        Self { result, task }
    }

    fn take(&mut self) -> Option<Result<T>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(oneshot::error::TryRecvError::Closed) => {
                Some(Err(anyhow!("Preview worker stopped")))
            }
            Err(oneshot::error::TryRecvError::Empty) => None,
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TerminalMetrics {
    pub cell: (u16, u16),
    pub foreground: Option<[u8; 3]>,
}

#[derive(Clone, Copy)]
pub(crate) enum Navigation {
    Page(bool),
    Zoom(bool),
    Layout(PreviewLayout),
    Scroll { forward: bool, horizontal: bool },
}

impl std::str::FromStr for Navigation {
    type Err = anyhow::Error;
    fn from_str(arg: &str) -> Result<Self> {
        ACTIONS
            .iter()
            .find_map(|&(name, action)| (name == arg).then_some(action))
            .ok_or_else(|| {
                anyhow!("Unknown Typst preview action '{arg}' (use Tab to list actions)")
            })
    }
}

pub(super) const ACTIONS: &[(&str, Navigation)] = &[
    ("fit-width", Navigation::Layout(PreviewLayout::FitWidth)),
    ("reading", Navigation::Layout(PreviewLayout::Reading)),
    ("fit-page", Navigation::Layout(PreviewLayout::FitPage)),
    ("zoom-in", Navigation::Zoom(true)),
    ("zoom-out", Navigation::Zoom(false)),
    ("next", Navigation::Page(true)),
    ("prev", Navigation::Page(false)),
    (
        "up",
        Navigation::Scroll {
            forward: false,
            horizontal: false,
        },
    ),
    (
        "down",
        Navigation::Scroll {
            forward: true,
            horizontal: false,
        },
    ),
    (
        "left",
        Navigation::Scroll {
            forward: false,
            horizontal: true,
        },
    ),
    (
        "right",
        Navigation::Scroll {
            forward: true,
            horizontal: true,
        },
    ),
];

fn preview_ink(editor: &Editor, foreground: Option<[u8; 3]>) -> Option<[u8; 3]> {
    if editor.config().typst_preview.colors == PreviewColors::Document {
        return None;
    }
    foreground.or_else(|| {
        if let Some(Color::Rgb(r, g, b)) = editor.theme.get("ui.text").fg {
            return Some([r, g, b]);
        }
        let light = match editor.theme.get("ui.background").bg {
            Some(Color::Rgb(r, g, b)) => {
                u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114 > 128_000
            }
            _ => false,
        };
        Some(if light { [0; 3] } else { [230; 3] })
    })
}

#[derive(Default)]
struct Output {
    book: Option<Arc<Book>>,
    strip: Option<Arc<Strip>>,
    frame: Option<Frame>,
    displayed: Option<(Arc<Strip>, Frame)>,
    render: Option<Task<Raster>>,
    raster: Option<Raster>,
}

#[derive(Clone, Copy)]
struct Frame {
    x: f32,
    y: f32,
    hover: Option<Hit>,
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        self.x == other.x
            && self.y == other.y
            && self.hover.map(Hit::area) == other.hover.map(Hit::area)
    }
}

pub(crate) struct Preview {
    pub doc: DocumentId,
    source: Option<tinymist::Source>,
    versions: Vec<(DocumentId, i32)>,
    export: Option<Task<Arc<Book>>>,
    follow: Option<follow::Follow>,
    pointer: Option<(u16, u16)>,
    last_cursor: Option<(DocumentId, i32, usize)>,
    output: Output,
    camera: Camera,
    size: Option<RasterSize>,
    configured_layout: PreviewLayout,
    error: Option<String>,
    pub placement: Option<ImagePlacement>,
    pub area: Rect,
}

impl Preview {
    pub fn new(doc: DocumentId, layout: PreviewLayout) -> Self {
        Self {
            doc,
            source: None,
            versions: Vec::new(),
            export: None,
            follow: None,
            pointer: None,
            last_cursor: None,
            output: Output::default(),
            camera: Camera {
                mode: layout,
                ..Default::default()
            },
            size: None,
            configured_layout: layout,
            error: None,
            placement: None,
            area: Rect::default(),
        }
    }

    fn step(&mut self, forward: bool) {
        let Some(strip) = &self.output.strip else {
            return;
        };
        let page = strip.page_at(self.camera.y + strip.center().1);
        let target = if forward {
            (page + 1).min(strip.len() - 1)
        } else {
            page.saturating_sub(1)
        };
        if target == page {
            return;
        }
        self.camera.y = strip.page_top(target);
        if let Some(sync) = &mut self.follow {
            sync.browse()
        }
    }

    pub fn set_layout(&mut self, mode: PreviewLayout) {
        self.camera = Camera {
            mode,
            ..Default::default()
        };
    }

    fn zoom(&mut self, increase: bool, pointer: Option<(u16, u16)>) {
        let (Some(size), Some(strip)) = (self.size, &self.output.strip) else {
            return;
        };
        self.camera.zoom = (self.camera.zoom + if increase { 1 } else { -1 }).clamp(-6, 9);
        if self.camera.mode == PreviewLayout::Reading {
            return;
        }
        let (x, y) = pointer.map_or(
            (f32::from(size.cols) / 2., f32::from(size.rows) / 2.),
            |(col, row)| {
                (
                    f32::from(col.saturating_sub(self.area.x)) + 0.5,
                    f32::from(row.saturating_sub(self.area.y + 1)) + 0.5,
                )
            },
        );
        let pos = (x * f32::from(size.cell.0), y * f32::from(size.cell.1));
        let anchor = strip.anchor(&self.camera, pos);
        let next = Strip::new(self.output.book.clone().unwrap(), size, &self.camera);
        next.restore(&mut self.camera, pos, anchor);
        self.output.strip = Some(Arc::new(next));
        self.output.frame = None;
        self.output.render = None;
    }

    fn scroll(&mut self, forward: bool, horizontal: bool) {
        let (Some(size), Some(strip)) = (self.size, &self.output.strip) else {
            return;
        };
        let dir = if forward { 3. } else { -3. };
        if horizontal {
            self.camera.x = (self.camera.x + dir * f32::from(size.cell.0)).clamp(0., strip.max_x);
        } else {
            self.camera.y = (self.camera.y + dir * f32::from(size.cell.1)).clamp(0., strip.max_y);
        }
        if let Some(sync) = &mut self.follow {
            sync.browse()
        }
    }

    pub fn leave(&mut self) {
        if self.pointer.take().is_some() {
            helix_event::request_redraw()
        }
    }

    fn hit(&self, strip: &Strip, x: f32, y: f32) -> Option<Hit> {
        let (col, row) = self.pointer?;
        let body = self.area.clip_top(1);
        if !(body.left()..body.right()).contains(&col)
            || !(body.top()..body.bottom()).contains(&row)
        {
            return None;
        }
        let cell = strip.size.cell;
        strip.hit(
            x,
            y,
            (
                (f32::from(col - body.x) + 0.5) * f32::from(cell.0),
                (f32::from(row - body.y) + 0.5) * f32::from(cell.1),
            ),
        )
    }

    pub fn mouse(&mut self, event: &MouseEvent) {
        use MouseEventKind::*;
        self.pointer = Some((event.column, event.row));
        match event.kind {
            Down(MouseButton::Left) => {
                if let (Some(sync), Some((strip, frame))) = (&self.follow, &self.output.displayed) {
                    if self.export.is_some()
                        || self
                            .output
                            .strip
                            .as_ref()
                            .is_none_or(|s| !Arc::ptr_eq(s, strip))
                    {
                        return; // A new compilation/layout hasn't reached the screen yet.
                    }
                    if let Some(hit) = self.hit(strip, frame.x, frame.y) {
                        sync.click(hit.page, hit.point())
                    }
                }
            }
            ScrollUp | ScrollDown if event.modifiers.contains(KeyModifiers::CONTROL) => {
                self.zoom(event.kind == ScrollUp, Some((event.column, event.row)))
            }
            ScrollUp | ScrollDown => self.scroll(
                event.kind == ScrollDown,
                event.modifiers.contains(KeyModifiers::SHIFT),
            ),
            ScrollLeft | ScrollRight => self.scroll(event.kind == ScrollRight, true),
            _ => (),
        }
    }

    pub fn navigate(&mut self, action: Navigation) {
        match action {
            Navigation::Page(forward) => self.step(forward),
            Navigation::Zoom(increase) => self.zoom(increase, None),
            Navigation::Layout(mode) => self.set_layout(mode),
            Navigation::Scroll {
                forward,
                horizontal,
            } => self.scroll(forward, horizontal),
        }
    }

    fn schedule_export(
        &mut self,
        editor: &Editor,
        ink: Option<[u8; 3]>,
        size: RasterSize,
    ) -> Result<()> {
        let doc = editor.document(self.doc).unwrap();
        let path = doc
            .path()
            .context("Name the Typst buffer to attach Tinymist")?;
        let client = tinymist::server(doc)?;
        // About one line of default 11pt body text per terminal row.
        let paper = self.camera.paper_width(size);
        if let Some(source) = &mut self.source {
            if source.client.id() == client.id()
                && source.path == path
                && (source.ink != ink || source.paper != paper)
                && source.restyle(ink, paper)?
            {
                self.versions.clear();
            }
        }
        if self.source.as_ref().is_none_or(|s| {
            s.client.id() != client.id() || s.path != path || s.ink != ink || s.paper != paper
        }) {
            let client = editor
                .language_servers
                .get_by_id(client.id())
                .context("Tinymist stopped")?;
            self.source = Some(tinymist::Source::new(client.clone(), path, ink, paper)?);
            self.follow = None;
            self.versions.clear();
        }
        // Tinymist sees unsaved included documents too. Refresh when any
        // buffer attached to this server changes, opens or closes.
        let versions = || {
            editor
                .documents()
                .filter(|d| d.supports_language_server(client.id()))
                .map(|d| (d.id(), d.version()))
        };
        if versions().ne(self.versions.iter().copied()) {
            self.versions.clear();
            self.versions.extend(versions());
            let source = self.source.as_ref().unwrap();
            let (client, path) = (source.client.clone(), source.export_path().to_owned());
            let previous = self.output.book.clone();
            self.export = Some(Task::new(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let pages = tinymist::export(client, path).await?;
                tokio::task::spawn_blocking(move || Book::update(pages, previous.as_ref())).await?
            }));
            self.error = None;
        }
        Ok(())
    }

    fn update(&mut self, editor: &Editor, ink: Option<[u8; 3]>, size: RasterSize) {
        self.size = Some(size);
        if let Err(err) = self.schedule_export(editor, ink, size) {
            self.export = None;
            self.source = None;
            self.follow = None;
            self.error = Some(err.to_string());
        }
        let mut refreshed = false;
        let mut changed = false;
        if let Some(result) = self.export.as_mut().and_then(Task::take) {
            self.export = None;
            match result {
                Ok(book) => {
                    changed = self
                        .output
                        .book
                        .as_ref()
                        .is_none_or(|old| !Arc::ptr_eq(old, &book));
                    self.output.book = Some(book);
                    refreshed = true;
                    if self.follow.is_none() {
                        if let Some(src) = &self.source {
                            self.follow = Some(follow::Follow::new(
                                src.client.clone(),
                                src.export_path().to_owned(),
                            ));
                        }
                    }
                }
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
        let Some(book) = self.output.book.as_ref() else {
            return;
        };
        if changed
            || self
                .output
                .strip
                .as_ref()
                .is_none_or(|s| !s.matches(size, &self.camera))
        {
            let next = Strip::new(book.clone(), size, &self.camera);
            if let Some(prev) = &self.output.strip {
                let anchor = prev.anchor(&self.camera, prev.center());
                next.restore(&mut self.camera, next.center(), anchor);
            } else {
                self.camera.y = next.page_top(0);
            }
            self.output.strip = Some(Arc::new(next));
            self.output.render = None;
            self.output.frame = None;
        }
        let strip = self.output.strip.as_ref().unwrap();
        if let Some(sync) = &mut self.follow {
            let (view, doc) = current_ref!(editor);
            let pos = doc
                .selection(view.id)
                .primary()
                .cursor(doc.text().slice(..));
            let key = (doc.id(), doc.version(), pos);
            if self.camera.mode != PreviewLayout::Reading {
                self.last_cursor = None;
                sync.update(None, false);
            } else if self.export.is_none() && (refreshed || self.last_cursor != Some(key)) {
                self.last_cursor = Some(key);
                let cursor = (|| {
                    if !doc.supports_language_server(self.source.as_ref()?.client.id()) {
                        return None;
                    }
                    let path = doc.path()?.to_owned();
                    let text = doc.text();
                    let mut line = text.char_to_line(pos);
                    // Tinymist resolves the leaf to the left of a character offset.
                    // At EOF or on a blank line use the preceding rendered line.
                    let mut column = pos - text.line_to_char(line);
                    while line > 0 && text.line(line).chars().all(char::is_whitespace) {
                        line -= 1;
                        column = text.line(line).len_chars();
                    }
                    let len = text
                        .line(line)
                        .chars()
                        .take_while(|c| !matches!(c, '\r' | '\n'))
                        .count();
                    Some(follow::Cursor {
                        path,
                        line,
                        column: (column + 1).min(len),
                    })
                })();
                sync.update(cursor, refreshed);
            }
            if let Some(y) = sync.take().and_then(|(p, y)| strip.follow(p, y)) {
                self.camera.y = y;
            }
        }
        let frame = Frame {
            x: self.camera.x,
            y: self.camera.y,
            hover: self
                .follow
                .as_ref()
                .filter(|f| f.available())
                .and_then(|_| self.hit(strip, self.camera.x, self.camera.y)),
        };
        let out = &mut self.output;
        let strip = out.strip.as_ref().unwrap();
        if let Some(result) = out.render.as_mut().and_then(Task::take) {
            out.render = None;
            // Present the completed position even if another wheel event has
            // arrived. Discarding every intermediate result freezes the image
            // during a sustained scroll. Relayout already cancels obsolete jobs.
            if let Some(rendered) = out.frame {
                match result {
                    Ok(raster) => {
                        out.raster = Some(raster);
                        out.displayed = Some((strip.clone(), rendered));
                    }
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
        // Coalesce wheel events: only one raster job at a time for this page.
        if out.render.is_none() && out.frame != Some(frame) {
            let strip = Arc::clone(strip);
            out.frame = Some(frame);
            out.render = Some(Task::new(async move {
                tokio::task::spawn_blocking(move || strip.render(frame.x, frame.y, frame.hover))
                    .await?
            }));
        }
    }

    pub fn layout(
        &mut self,
        area: Rect,
        surface: &mut Buffer,
        editor: &Editor,
        metrics: TerminalMetrics,
    ) -> Rect {
        self.placement = None;
        self.area = Rect::default();
        if area.width < 4 || area.height < 2 {
            return area;
        }
        let left = area.width.div_ceil(2);
        self.area = area.clip_left(left);
        surface.clear(self.area);
        let body = self.area.clip_top(1);
        let configured = editor.config().typst_preview.layout;
        if configured != self.configured_layout {
            self.configured_layout = configured;
            self.set_layout(configured);
        }
        let ink = preview_ink(editor, metrics.foreground);
        self.update(
            editor,
            ink,
            RasterSize {
                cols: body.width,
                rows: body.height,
                cell: metrics.cell,
            },
        );
        let heading = if let Some(err) = &self.error {
            err.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        } else if let Some(strip) = &self.output.strip {
            let doc = editor.document(self.doc).unwrap();
            format!(
                "{}/{} · {} {:.0}% · {}{}",
                strip.page_at(self.camera.y + strip.center().1) + 1,
                strip.len(),
                match self.camera.mode {
                    PreviewLayout::FitPage => "page",
                    PreviewLayout::FitWidth => "width",
                    PreviewLayout::Reading => "reading",
                },
                self.camera.factor() * 100.,
                doc.display_name(),
                if self.export.is_some() {
                    " · compiling"
                } else if self.follow.as_ref().is_some_and(|f| !f.available()) {
                    " · source sync unavailable"
                } else {
                    ""
                }
            )
        } else {
            "Compiling with Tinymist…".into()
        };
        let style = editor.theme.get(if self.error.is_some() {
            "error"
        } else {
            "ui.statusline"
        });
        surface.set_style(self.area.with_height(1), style);
        surface.set_stringn(body.x, self.area.y, &heading, body.width.into(), style);
        if let Some(r) = &self.output.raster {
            if r.cols <= body.width && r.rows <= body.height {
                self.placement = Some(ImagePlacement {
                    png: Arc::clone(&r.png),
                    area: Rect::new(
                        body.x + (body.width - r.cols) / 2,
                        body.y + (body.height - r.rows) / 2,
                        r.cols,
                        r.rows,
                    ),
                });
            }
        }
        area.with_width(left)
    }
}
