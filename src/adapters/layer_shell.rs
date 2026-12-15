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

use crate::domain::bar::{blot_x, BarFrame};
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
    _pool: wl_shm_pool::WlShmPool,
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
        if surface.drawn.is_dry() && !frame.is_dry() {
            // Ink starts: pick up theme changes.
            surface.ink.palette = Palette::load(&surface.opts.colors);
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

        Ok(Self {
            file,
            _pool: pool,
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
    /// Wet halo around the blots.
    halo: [f32; 3],
    /// The blots.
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

/// Size of the linear-to-sRGB lookup table.
const LUT: usize = 1024;

/// The renderer: buffers allocated once per size, reused every frame.
struct Ink {
    palette: Palette,
    width: usize,
    height: usize,
    /// Paper fibers, which roughen the edges of the ink.
    noise: Vec<f32>,
    field: Vec<f32>,
    /// Coverage of the bar's rounded shape.
    mask: Vec<f32>,
    pixels: Vec<u8>,
    /// Linear light to sRGB in [0, 1].
    to_srgb: Vec<f32>,
}

impl Ink {
    fn new(palette: Palette) -> Self {
        Self {
            palette,
            width: 0,
            height: 0,
            noise: Vec::new(),
            field: Vec::new(),
            mask: Vec::new(),
            pixels: Vec::new(),
            to_srgb: (0..=LUT)
                .map(|i| (i as f32 / LUT as f32).powf(1. / 2.2))
                .collect(),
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
        self.mask = (0..width * height)
            .map(|i| {
                let (x, y) = ((i % width) as f32 + 0.5, (i / width) as f32 + 0.5);
                rounded_mask(x, y, w, h, radius)
            })
            .collect();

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
        self.noise = (0..width * height)
            .map(|i| {
                let (x, y) = ((i % width) as f32, (i / width) as f32);
                (value(x / 7., y / 2.5) * 0.65 + value(x / 2., y / 1.2) * 0.35) - 0.5
            })
            .collect();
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
        self.field.fill(0.);
        self.pixels.fill(0);
        if frame.is_dry() {
            return &self.pixels;
        }

        let (w, h) = (width as f32, height as f32);
        let spacing = w / ALL as f32;

        // Blots: soft-edged metaballs that swell with their band.
        for (band, &level) in frame.blots.iter().enumerate() {
            if level < 0.01 {
                continue;
            }
            let cx = blot_x(band) * w;
            // Distinct blots, which only touch when loud.
            let rx = spacing * (0.3 + 1.0 * level);
            let ry = 1. + level * h * 0.9;
            splat(
                &mut self.field,
                width,
                height,
                cx,
                h / 2.,
                rx,
                ry,
                0.55 + 0.7 * level,
            );
        }

        // Droplets: small, fading.
        for droplet in frame.droplets() {
            let r = droplet.radius * h;
            splat(
                &mut self.field,
                width,
                height,
                droplet.x * w,
                droplet.y * h,
                r,
                r,
                1.1 * droplet.alpha,
            );
        }

        let Palette { halo, body, core } = self.palette;
        let lut = |c: f32| self.to_srgb[((c.clamp(0., 1.) * LUT as f32) as usize).min(LUT)];
        for (i, &f) in self.field.iter().enumerate() {
            if f <= 0.02 {
                continue;
            }
            // The paper only roughens edges of ink that is there.
            let v = f + self.noise[i] * 0.3 * (f * 4.).min(1.);
            if v <= 0.1 {
                continue;
            }

            // A faint wet halo, the blot with a crisp but ragged edge, and hot cores.
            let wet = smoothstep(0.1, 0.38, v) * 0.25;
            let blot = smoothstep(0.38, 0.5, v);
            let hot = smoothstep(0.95, 1.6, v);
            let a = wet.max(blot * 0.75) * alpha * self.mask[i];
            if a <= 0. {
                continue;
            }
            let rgb = mix3(mix3(halo, body, blot), core, hot * 0.6);

            // ARGB8888 is B, G, R, A in memory on little-endian, premultiplied.
            let out = &mut self.pixels[i * 4..i * 4 + 4];
            out[0] = (lut(rgb[2]) * a * 255. + 0.5) as u8;
            out[1] = (lut(rgb[1]) * a * 255. + 0.5) as u8;
            out[2] = (lut(rgb[0]) * a * 255. + 0.5) as u8;
            out[3] = (a * 255. + 0.5) as u8;
        }

        &self.pixels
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
}

/// Adds an elliptic metaball to the field.
#[allow(clippy::too_many_arguments)]
fn splat(
    field: &mut [f32],
    width: usize,
    height: usize,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    strength: f32,
) {
    if rx <= 0. || ry <= 0. {
        return;
    }
    let x0 = (cx - rx).floor().max(0.) as usize;
    let x1 = ((cx + rx).ceil().max(0.) as usize).min(width);
    let y0 = (cy - ry).floor().max(0.) as usize;
    let y1 = ((cy + ry).ceil().max(0.) as usize).min(height);
    for y in y0..y1 {
        let dy = (y as f32 + 0.5 - cy) / ry;
        let row = &mut field[y * width..(y + 1) * width];
        for (x, f) in row.iter_mut().enumerate().take(x1).skip(x0) {
            let dx = (x as f32 + 0.5 - cx) / rx;
            let q = dx * dx + dy * dy;
            if q < 1. {
                *f += strength * (1. - q) * (1. - q);
            }
        }
    }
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
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            if let Some(buffers) = &mut state.buffers {
                buffers.busy[*slot] = false;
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
    use crate::domain::bar::Droplet;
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
    fn loud_bass_inks_the_middle_but_not_the_rounded_corners() {
        let mut ink = ink();
        let mut frame = BarFrame::DRY;
        frame.blots[0] = 1.;
        frame.blots[BANDS] = 1.;
        let pixels = ink.render(&frame, 200, 17, 8.5, 0.8).to_vec();
        let alpha = |x: usize, y: usize| pixels[(y * 200 + x) * 4 + 3];
        assert!(alpha(100, 8) > 100);
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(199, 16), 0);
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
        let start = std::time::Instant::now();
        let n = 600;
        for i in 0..n {
            frame.blots[i % ALL] = (i % 10) as f32 / 10.;
            ink.render(&frame, 450, 12, 5.7, 0.8);
        }
        let per = start.elapsed() / n as u32;
        println!(
            "render: {per:?} per frame, {:.2}% of a core at 60 fps",
            per.as_secs_f64() * 60. * 100.
        );
    }
}
