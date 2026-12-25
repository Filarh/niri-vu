//! The bar sink: a layer-shell surface behind a top bar, with exactly the bar's geometry, that
//! shows the bar meter as sumi-e ink blots. It sits on the bottom layer, so the bar's background
//! effect (such as niri's oil paint) paints over it, and it takes no input.
//!
//! It draws on the CPU into shared memory at a third of the resolution, which the compositor scales
//! up.
//! Drawing is driven by the compositor's frame callbacks, which it doesn't send while the bar
//! isn't visible; unchanged frames are skipped, and once the ink is dry nothing is drawn at all.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::domain::bar::{BarFrame, BrushAnchor};
use crate::domain::spectrum::ALL;
use crate::ports::BarSink;

/// Buffer pixels per logical pixel: a third of the resolution, which the oil paint over it hides.
const RESOLUTION: f32 = 1. / 3.;

pub struct BarOptions {
    /// Height of the bar in logical pixels.
    pub height: u32,
    /// Margins of the bar: top, and left and right.
    pub margin_top: i32,
    pub margin_x: i32,
    /// Corner radius of the bar in logical pixels.
    pub radius: f32,
    /// Opacity of the ink.
    pub alpha: f32,
    /// Most frames per second. Every frame makes the compositor redo the bar's background effect
    /// (such as niri's oil paint) over the ink, so this is mostly the compositor's cost.
    pub fps: f64,
    /// GTK CSS file with `@define-color` lines for primary, primary_container and tertiary.
    pub colors: PathBuf,
}

pub struct LayerShellBar {
    conn: Connection,
    queue: EventQueue<Surface>,
    surface: Surface,
}

struct Surface {
    qh: QueueHandle<Surface>,
    shm: wl_shm::WlShm,
    wl_surface: wl_surface::WlSurface,
    _layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    viewport: wp_viewport::WpViewport,
    /// Configured size in logical pixels.
    size: (u32, u32),
    buffers: Option<Buffers>,
    /// A frame callback is pending: the compositor isn't ready for another frame yet.
    frame_pending: bool,
    /// The latest frame, waiting to be drawn.
    latest: Option<BarFrame>,
    /// The last frame drawn, and when.
    drawn: BarFrame,
    drawn_at: Option<Instant>,
    closed: bool,
    ink: Ink,
    opts: BarOptions,
}

/// Two shared-memory buffers, so one can be drawn while the compositor reads the other.
struct Buffers {
    file: File,
    buffers: [wl_buffer::WlBuffer; 2],
    busy: [bool; 2],
    width: usize,
    height: usize,
}

impl LayerShellBar {
    pub fn new(opts: BarOptions) -> Result<Self, Box<dyn std::error::Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Surface>(&conn)?;
        let qh = queue.handle();

        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
        let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
        let viewporter: wp_viewporter::WpViewporter = globals.bind(&qh, 1..=1, ())?;

        let wl_surface = compositor.create_surface(&qh, ());
        let layer = layer_shell.get_layer_surface(
            &wl_surface,
            None,
            zwlr_layer_shell_v1::Layer::Bottom,
            String::from("niri-vu-bar"),
            &qh,
            (),
        );
        // Exactly the bar's place: anchored to the top edge with the bar's margins and height.
        use zwlr_layer_surface_v1::Anchor;
        layer.set_anchor(Anchor::Top | Anchor::Left | Anchor::Right);
        layer.set_size(0, opts.height);
        layer.set_margin(opts.margin_top, opts.margin_x, 0, opts.margin_x);
        // -1: keep that place even though the bar reserves it (exclusive zone 0 would move the
        // surface below the bar, over windows).
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);

        // Take no input.
        let region = compositor.create_region(&qh, ());
        wl_surface.set_input_region(Some(&region));
        region.destroy();

        let viewport = viewporter.get_viewport(&wl_surface, &qh, ());
        wl_surface.commit();

        let mut surface = Surface {
            qh,
            shm,
            wl_surface,
            _layer: layer,
            viewport,
            size: (0, 0),
            buffers: None,
            frame_pending: false,
            latest: None,
            drawn: BarFrame::DRY,
            drawn_at: None,
            closed: false,
            ink: Ink::new(Palette::load(&opts.colors)),
            opts,
        };
        queue.roundtrip(&mut surface)?;

        Ok(Self {
            conn,
            queue,
            surface,
        })
    }

    /// A file descriptor to watch for Wayland events.
    pub fn fd(&self) -> io::Result<OwnedFd> {
        self.conn.as_fd().try_clone_to_owned()
    }

    /// Reads and handles pending Wayland events. Returns false once the bar is gone.
    pub fn dispatch(&mut self) -> bool {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => (),
                Err(wayland_client::backend::WaylandError::Io(err))
                    if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    eprintln!("niri-vu: bar: lost the Wayland connection: {err}");
                    self.surface.closed = true;
                }
            }
        }
        if let Err(err) = self.queue.dispatch_pending(&mut self.surface) {
            eprintln!("niri-vu: bar: Wayland error: {err}");
            self.surface.closed = true;
        }
        let _ = self.conn.flush();
        !self.surface.closed
    }
}

impl BarSink for LayerShellBar {
    fn show(&mut self, frame: &BarFrame) {
        let surface = &mut self.surface;
        // Nothing worth a new frame: every frame makes the compositor redo the bar's background
        // effect, so small changes wait until they add up.
        if surface.latest.is_none() && !worth_drawing(frame, &surface.drawn) {
            return;
        }
        if !frame.is_dry() && surface.latest.as_ref().unwrap_or(&surface.drawn).is_dry() {
            // Reload once on the transition, even when the first wet frame is waiting for a buffer.
            surface.ink.pigment = Palette::load(&surface.opts.colors).ramp();
        }
        surface.latest = Some(frame.clone());
        if !surface.frame_pending {
            surface.draw();
            let _ = self.conn.flush();
        }
    }
}

impl Surface {
    /// Draws the latest frame, then waits for the compositor's frame callback before the next.
    fn draw(&mut self) {
        let (lw, lh) = self.size;
        if lw == 0 || lh == 0 || self.closed {
            return;
        }
        if self.latest.is_none() {
            return;
        }
        // Keep to the frame rate; the latest frame waits for a later tick.
        let interval = Duration::from_secs_f64(1. / self.opts.fps);
        let dry = self.latest.as_ref().is_some_and(BarFrame::is_dry);
        if !dry && self.drawn_at.is_some_and(|at| at.elapsed() < interval) {
            return;
        }
        let Some(frame) = self.latest.take() else {
            return;
        };
        let width = ((lw as f32 * RESOLUTION).ceil() as usize).max(1);
        let height = ((lh as f32 * RESOLUTION).ceil() as usize).max(1);

        if self
            .buffers
            .as_ref()
            .is_none_or(|b| b.width != width || b.height != height)
        {
            match Buffers::new(&self.shm, &self.qh, width, height) {
                Ok(buffers) => self.buffers = Some(buffers),
                Err(err) => {
                    eprintln!("niri-vu: bar: error creating buffers: {err}");
                    self.closed = true;
                    return;
                }
            }
        }
        let buffers = self.buffers.as_mut().unwrap();
        let Some(slot) = buffers.busy.iter().position(|busy| !busy) else {
            // Both buffers are with the compositor: draw once one comes back.
            self.latest = Some(frame);
            return;
        };

        let radius = self.opts.radius * RESOLUTION;
        let pixels = self
            .ink
            .render(&frame, width, height, radius, self.opts.alpha);
        let offset = (slot * width * height * 4) as u64;
        if let Err(err) = buffers.file.write_all_at(pixels, offset) {
            eprintln!("niri-vu: bar: error writing a buffer: {err}");
            return;
        }

        buffers.busy[slot] = true;
        self.wl_surface.attach(Some(&buffers.buffers[slot]), 0, 0);
        self.wl_surface
            .damage_buffer(0, 0, width as i32, height as i32);
        self.viewport.set_destination(lw as i32, lh as i32);
        // Pace by the compositor while ink shows; a dry frame is the last one.
        if !frame.is_dry() {
            self.wl_surface.frame(&self.qh, ());
            self.frame_pending = true;
        }
        self.wl_surface.commit();
        self.drawn = frame;
        self.drawn_at = Some(Instant::now());
    }
}

impl Buffers {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<Surface>,
        width: usize,
        height: usize,
    ) -> io::Result<Self> {
        let size = width * height * 4;
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("niri-vu-bar-{}", std::process::id()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        // Only the compositor needs it, through the descriptor.
        fs::remove_file(&path)?;
        file.set_len((size * 2) as u64)?;

        let pool = shm.create_pool(file.as_fd(), (size * 2) as i32, qh, ());
        let stride = (width * 4) as i32;
        let buffers = [0usize, 1].map(|slot| {
            pool.create_buffer(
                (slot * size) as i32,
                width as i32,
                height as i32,
                stride,
                wl_shm::Format::Argb8888,
                qh,
                slot,
            )
        });

        pool.destroy();

        Ok(Self {
            file,
            buffers,
            busy: [false; 2],
            width,
            height,
        })
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        for buffer in &self.buffers {
            buffer.destroy();
        }
    }
}

/// Colors of the ink, in linear light.
#[derive(Clone, Copy)]
struct Palette {
    /// Main pigment, bright on a dark theme and deep on a light theme.
    halo: [f32; 3],
    /// Dilute wash.
    body: [f32; 3],
    /// Hot cores of loud blots.
    core: [f32; 3],
}

impl Palette {
    fn load(path: &Path) -> Self {
        let mut palette = Self {
            halo: srgb(0xffb3b4),
            body: srgb(0xb3263a),
            core: srgb(0xf2c14e),
        };
        let Ok(css) = fs::read_to_string(path) else {
            return palette;
        };
        for line in css.lines() {
            let mut words = line.split_whitespace();
            if words.next() != Some("@define-color") {
                continue;
            }
            let (Some(name), Some(value)) = (words.next(), words.next()) else {
                continue;
            };
            let Some(hex) = value
                .trim_end_matches(';')
                .strip_prefix('#')
                .and_then(|h| u32::from_str_radix(h, 16).ok())
            else {
                continue;
            };
            match name {
                "primary" => palette.halo = srgb(hex),
                "primary_container" => palette.body = srgb(hex),
                "tertiary" => palette.core = srgb(hex),
                _ => (),
            }
        }
        palette
    }
}

fn srgb(hex: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| (((hex >> shift) & 0xff) as f32 / 255.).powf(2.2))
}

/// A brush mark has a loaded heel and a much longer, thinning end. Vary the
/// rake and the bend as well as the pressure, even on a mono signal.
struct Stroke {
    root: BrushAnchor,
    reach: f32,
    weight: f32,
    rake: f32,
    bend: f32,
}

impl Stroke {
    fn new(band: usize) -> Self {
        let mut rng = crate::domain::rng::Rng::new(595 + band as u64);
        let mut sample = || rng.next() as f32;
        Self {
            root: BrushAnchor::new(band),
            reach: 0.69 + sample() * 1.02,
            weight: 0.6 + sample() * 0.65,
            rake: (sample() - 0.5) * 0.68,
            bend: (sample() - 0.5) * 0.66,
        }
    }
}

/// The paper's texture. It and the ink's field are stored column by column, so that a stroke,
/// drawn across the bar, runs along memory.
#[derive(Default)]
struct Paper {
    grain: Vec<f32>,
    /// Part of the pigment that the fibers let through.
    intake: Vec<f32>,
    mask: Vec<f32>,
}

/// The renderer: buffers allocated once per size, reused every frame.
struct Ink {
    width: usize,
    height: usize,
    strokes: [Stroke; ALL],
    paper: Paper,
    field: Vec<f32>,
    pixels: Vec<u8>,
    /// Premultiplied BGRA at each ink density. Rebuilt only on a palette change.
    pigment: [[f32; 4]; 256],
}

impl Ink {
    fn new(palette: Palette) -> Self {
        Self {
            width: 0,
            height: 0,
            strokes: std::array::from_fn(Stroke::new),
            paper: Paper::default(),
            field: Vec::new(),
            pixels: Vec::new(),
            pigment: palette.ramp(),
        }
    }

    fn resize(&mut self, width: usize, height: usize, radius: f32) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.field = vec![0.; width * height];
        self.pixels = vec![0; width * height * 4];
        let (w, h) = (width as f32, height as f32);
        // Value noise stretched along the bar, at two scales.
        let hash = |x: i32, y: i32| {
            let mut h = (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841);
            h ^= h >> 13;
            h = h.wrapping_mul(0x5bd1_e995);
            (h >> 8) as f32 / (1 << 24) as f32
        };
        let value = |x: f32, y: f32| {
            let (xi, yi) = (x.floor() as i32, y.floor() as i32);
            let (tx, ty) = (x - x.floor(), y - y.floor());
            let (tx, ty) = (tx * tx * (3. - 2. * tx), ty * ty * (3. - 2. * ty));
            let a = hash(xi, yi) + (hash(xi + 1, yi) - hash(xi, yi)) * tx;
            let b = hash(xi, yi + 1) + (hash(xi + 1, yi + 1) - hash(xi, yi + 1)) * tx;
            a + (b - a) * ty
        };

        let texture = |sample: &dyn Fn(f32, f32) -> f32| -> Vec<f32> {
            (0..width * height)
                .map(|i| sample((i / height) as f32 + 0.5, (i % height) as f32 + 0.5))
                .collect()
        };
        self.paper = Paper {
            grain: texture(&|x, y| {
                (value(x / 4., y / 2.5) - 0.5) * 0.93 + (value(x, y) - 0.5) * 0.64
            }),
            intake: texture(&|x, y| {
                let warp = value(x / 13., y / 7.);
                let fibers = value(x / 8., y + 3. * warp);
                1. - 0.84 * smoothstep(0.54, 0.8, fibers)
            }),
            mask: texture(&|x, y| rounded_mask(x, y, w, h, radius)),
        };
    }

    /// Renders premultiplied ARGB8888 pixels.
    fn render(
        &mut self,
        frame: &BarFrame,
        width: usize,
        height: usize,
        radius: f32,
        alpha: f32,
    ) -> &[u8] {
        self.resize(width, height, radius);
        self.pixels.fill(0);
        if frame.is_dry() {
            return &self.pixels;
        }
        self.field.fill(0.);

        let (w, h) = (width as f32, height as f32);
        let spacing = w / ALL as f32;
        for ((stroke, &level), &tilt) in self.strokes.iter().zip(&frame.blots).zip(&frame.tilt) {
            if level == 0. {
                continue;
            }
            let root = stroke.root.tilted(tilt);
            let cx = root.x * w;
            let cy = root.y * h;
            let reach = spacing * (0.34 + level * 0.72) * (stroke.reach - 0.36 * tilt);
            let heel = spacing * (0.11 + level * 0.30);
            let radius = h * (0.105 + 0.32 * level) * stroke.weight;
            // Retain the midtones and fade the last trace smoothly to zero.
            let density = level.sqrt().min(4. * level) * (0.98 + stroke.weight * 0.45);
            let (left, right) = if root.dir > 0. {
                (heel, reach)
            } else {
                (reach, heel)
            };
            let x0 = (cx - left).floor().max(0.) as usize;
            let x1 = ((cx + right).ceil() as usize).min(width);
            for x in x0..x1 {
                let dx = root.dir * (x as f32 + 0.5 - cx);
                let t = dx / if dx > 0. { reach } else { heel };
                if t.abs() > 1. {
                    continue;
                }
                // Keep the heel broad while the tip curves away from it.
                let along = if t < 0. { t * 0.3 } else { t };
                let center = cy
                    + h * ((stroke.rake - tilt * 0.5) * along + stroke.bend * along * along)
                        * (0.32 + 0.68 * level);
                let spread = radius * (1. - along * (0.55 + tilt * 0.27));
                let y0 = (center - spread * 1.25).floor().max(0.) as usize;
                let y1 = ((center + spread * 1.25).ceil() as usize).min(height);
                let load = 1. - t * t * (1. - 0.12 * along);
                if y0 >= y1 {
                    continue;
                }
                let column = x * height + y0..x * height + y1;
                let field = &mut self.field[column.clone()];
                let grain = &self.paper.grain[column.clone()];
                let intake = &self.paper.intake[column];
                let rows = y0 as i32..;
                for (((f, grain), intake), y) in field.iter_mut().zip(grain).zip(intake).zip(rows) {
                    let v = (y as f32 + 0.5 - center) / spread;
                    let pressure = load - v * v + grain * (0.9 + along * 0.3);
                    // Fibers pull pigment out once. Adjacent strokes can touch
                    // without their faint edges adding up to a solid ribbon.
                    let deposit = pressure * intake * density;
                    *f = f.max(deposit);
                }
            }
        }

        // A droplet doesn't have bristle gaps, even when it lands on dry paper.
        for droplet in frame.droplets() {
            let r = droplet.radius * h;
            let cx = droplet.x * w;
            let cy = droplet.y * h;
            let x0 = (cx - r - 0.5).max(0.) as usize;
            let x1 = ((cx + r + 0.5).ceil() as usize).min(width);
            let y0 = (cy - r - 0.5).max(0.) as usize;
            let y1 = ((cy + r + 0.5).ceil() as usize).min(height);
            for y in y0..y1 {
                for x in x0..x1 {
                    let d2 = (x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2);
                    let deposit = (r + 0.5 - d2.sqrt()).min(1.) * droplet.alpha * 1.65;
                    let f = &mut self.field[x * height + y];
                    *f = f.max(deposit);
                }
            }
        }

        for (y, row) in self.pixels.chunks_exact_mut(width * 4).enumerate() {
            let field = self.field[y..].iter().step_by(height);
            let mask = self.paper.mask[y..].iter().step_by(height);
            for ((out, &f), mask) in row.chunks_exact_mut(4).zip(field).zip(mask) {
                if f < 0.02 {
                    continue;
                }
                let color = self.pigment[((f * 170.) as usize).min(255)];
                let a = alpha * mask;
                out.copy_from_slice(&color.map(|c| (c * a + 0.5) as u8));
            }
        }
        &self.pixels
    }
}

impl Palette {
    fn ramp(self) -> [[f32; 4]; 256] {
        std::array::from_fn(|i| {
            let density = i as f32 / 170.;
            let wash = mix3(
                self.body,
                self.halo,
                0.11 + smoothstep(0.10, 1.05, density) * 0.76,
            );
            let [r, g, b] = mix3(wash, self.core, smoothstep(0.98, 1.43, density) * 0.85);
            let a = (smoothstep(0.02, 0.72, density) * 0.65 + density.min(1.) * 0.35) * 255.;
            [b, g, r, 1.].map(|v| v.powf(1. / 2.2) * a)
        })
    }
}

/// Smallest change of a blot worth a new frame.
const BLOT_STEP: f32 = 0.02;

/// Whether a frame differs visibly from the one drawn: a blot changed enough, droplets show, or
/// the ink dried or appeared.
fn worth_drawing(frame: &BarFrame, drawn: &BarFrame) -> bool {
    frame.droplet_count > 0
        || drawn.droplet_count > 0
        || frame.is_dry() != drawn.is_dry()
        || frame
            .blots
            .iter()
            .zip(&drawn.blots)
            .any(|(a, b)| (a - b).abs() >= BLOT_STEP)
        || frame
            .tilt
            .iter()
            .zip(&drawn.tilt)
            .any(|(a, b)| (a - b).abs() >= 0.07)
}

/// Coverage of a rounded rectangle the size of the bar.
fn rounded_mask(x: f32, y: f32, w: f32, h: f32, radius: f32) -> f32 {
    let r = radius.min(w / 2.).min(h / 2.);
    let qx = (x - w / 2.).abs() - (w / 2. - r);
    let qy = (y - h / 2.).abs() - (h / 2. - r);
    let outside = (qx.max(0.).powi(2) + qy.max(0.).powi(2)).sqrt() + qx.max(qy).min(0.) - r;
    (0.5 - outside).clamp(0., 1.)
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Surface {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Surface {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                state.size = (width, height);
                // Map with a clear frame, or redraw at the new size.
                state.latest = Some(state.drawn.clone());
                state.frame_pending = false;
                state.draw();
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => (),
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for Surface {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            if let Some(buffers) = &mut state.buffers {
                if &buffers.buffers[*slot] != buffer {
                    return;
                }
                buffers.busy[*slot] = false;
                if !state.frame_pending {
                    state.draw();
                }
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Surface {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            // The compositor wants a new frame: draw the latest, if there is one.
            state.frame_pending = false;
            state.draw();
        }
    }
}

delegate_noop!(Surface: ignore wl_compositor::WlCompositor);
delegate_noop!(Surface: ignore wl_shm::WlShm);
delegate_noop!(Surface: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Surface: ignore wl_region::WlRegion);
delegate_noop!(Surface: ignore wl_surface::WlSurface);
delegate_noop!(Surface: ignore wp_viewporter::WpViewporter);
delegate_noop!(Surface: ignore wp_viewport::WpViewport);
delegate_noop!(Surface: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::bar::{blot_x, Droplet};
    use crate::domain::spectrum::BANDS;

    fn ink() -> Ink {
        Ink::new(Palette::load(Path::new("/nonexistent")))
    }

    #[test]
    fn dry_frames_render_transparent() {
        let mut ink = ink();
        let pixels = ink.render(&BarFrame::DRY, 100, 17, 8.5, 0.8);
        assert!(pixels.iter().all(|p| *p == 0));
    }

    #[test]
    fn ink_gets_denser_towards_the_core_without_hollow_rings() {
        let ink = ink();
        for pair in ink.pigment.windows(2) {
            assert!(pair[0][3] <= pair[1][3]);
        }
        assert!(ink.pigment[255][3] > 250.);
    }

    #[test]
    fn broadband_ink_leaves_gaps_and_clears_the_same_buffer() {
        let mut ink = ink();
        let mut frame = BarFrame::DRY;
        frame.blots.fill(0.8);
        let pixels = ink.render(&frame, 450, 12, 5.7, 0.8);
        let storage = pixels.as_ptr();
        assert!(pixels
            .chunks_exact(4)
            .all(|p| p[..3].iter().all(|&c| c <= p[3])));
        let mut lit = 0;
        let mut gaps = 0;
        for x in 0..450 {
            let peak = (0..12)
                .map(|y| pixels[(y * 450 + x) * 4 + 3])
                .max()
                .unwrap();
            lit += usize::from(peak >= 140);
            gaps += usize::from(peak < 20);
        }
        assert!(lit > 100, "weak ink, {lit} lit columns");
        assert!(gaps > 20, "continuous ribbon, {gaps} faint columns");

        let dry = ink.render(&BarFrame::DRY, 450, 12, 5.7, 0.8);
        assert_eq!(storage, dry.as_ptr());
        assert!(dry.iter().all(|p| *p == 0));
    }

    #[test]
    fn loud_bass_inks_the_middle_but_not_the_rounded_corners() {
        let mut ink = ink();
        let mut frame = BarFrame::DRY;
        frame.blots[0] = 1.;
        frame.blots[BANDS] = 1.;
        let pixels = ink.render(&frame, 200, 17, 8.5, 0.8).to_vec();
        let alpha = |x: usize, y: usize| pixels[(y * 200 + x) * 4 + 3];
        // Bass straddles the midpoint. A single pixel between bands can be dry.
        for band in [0, BANDS] {
            let x = (blot_x(band) * 200.) as usize;
            assert!((6..=10).any(|y| alpha(x, y) > 100));
        }
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(199, 16), 0);
    }

    #[test]
    fn moderate_bass_keeps_the_two_channels_separate() {
        let mut ink = ink();
        let mut frame = BarFrame::DRY;
        frame.blots[0] = 0.5;
        frame.blots[BANDS] = 0.5;
        let pixels = ink.render(&frame, 480, 34, 17., 0.8);
        let visible = |x: usize| (0..34).any(|y| pixels[(y * 480 + x) * 4 + 3] > 0);
        assert!(visible(230) && visible(250));
        assert!(!visible(240));
    }

    #[test]
    fn droplets_outside_the_bar_are_clipped_safely() {
        let mut ink = ink();
        let mut frame = BarFrame::DRY;
        frame.droplets[0] = Droplet {
            x: -0.5,
            y: 2.,
            radius: 0.3,
            alpha: 1.,
        };
        frame.droplet_count = 1;
        ink.render(&frame, 200, 17, 8.5, 0.8);
    }

    #[test]
    fn small_changes_wait_and_drying_is_drawn() {
        let mut a = BarFrame::DRY;
        a.blots[3] = 0.5;
        let mut b = a.clone();
        b.blots[3] = 0.51;
        assert!(!worth_drawing(&b, &a));
        b.tilt[3] = 0.1;
        assert!(worth_drawing(&b, &a));
        b.tilt[3] = 0.;
        b.blots[3] = 0.55;
        assert!(worth_drawing(&b, &a));
        assert!(worth_drawing(&BarFrame::DRY, &a));
        assert!(!worth_drawing(&BarFrame::DRY, &BarFrame::DRY));
    }

    #[test]
    fn palette_reads_matugen_colors() {
        let path = std::env::temp_dir().join(format!("niri-vu-colors-{}", std::process::id()));
        fs::write(&path, "@define-color primary_container #000000;\n").unwrap();
        let palette = Palette::load(&path);
        fs::remove_file(&path).unwrap();
        assert_eq!(palette.body, [0.; 3]);
        assert_eq!(palette.halo, srgb(0xffb3b4));
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// `cargo test --release -- --ignored --nocapture render_cost`
    #[test]
    #[ignore]
    fn render_cost() {
        let mut ink = Ink::new(Palette::load(Path::new("/nonexistent")));
        let mut frame = BarFrame::DRY;
        frame.blots = [0.8; ALL];
        frame.droplet_count = 20;
        for (i, drop) in frame.droplets[..frame.droplet_count].iter_mut().enumerate() {
            drop.x = (i as f32 + 0.5) / 20.;
            drop.y = if i % 2 == 0 { 0.25 } else { 0.75 };
            drop.radius = 0.075;
            drop.alpha = 0.85;
        }
        ink.render(&frame, 450, 12, 5.7, 0.8);
        let start = std::time::Instant::now();
        let n = 3000;
        for i in 0..n {
            frame.blots[i % ALL] = (i % 10) as f32 / 10.;
            std::hint::black_box(ink.render(&frame, 450, 12, 5.7, 0.8));
        }
        let per = start.elapsed() / n as u32;
        println!(
            "render: {per:?} per frame, {:.2}% of a core at 20 fps",
            per.as_secs_f64() * 20. * 100.
        );
    }
}
