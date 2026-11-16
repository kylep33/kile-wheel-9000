//! The overlay on KDE: a layer-shell surface on the overlay layer, which KWin keeps above
//! every window, never focuses, and with an empty input region lets every click through.
//! It lives on a thread of its own, fed the same frames the GNOME extension is.

use std::sync::mpsc::{self, Receiver, Sender};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm, registry_handlers,
};
use tracing::warn;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, EventQueue, QueueHandle};

const NAMESPACE: &str = "kile-wheel-9000";

const BYTES_PER_PIXEL: i32 = 4;

/// What `ShowFrame` carries: a premultiplied RGBA file, and where it goes in logical pixels.
#[derive(Debug)]
pub struct Frame {
    pub path: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub pixel_width: i32,
    pub pixel_height: i32,
}

#[derive(Debug)]
pub enum Request {
    Show(Frame),
    Hide,
}

/// Connects up front, so a compositor without layer shell is reported at startup.
pub fn start() -> Result<Sender<Request>, String> {
    let connection =
        Connection::connect_to_env().map_err(|error| format!("could not reach the Wayland compositor: {error}"))?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&connection).map_err(|error| format!("could not list Wayland globals: {error}"))?;
    let handle = queue.handle();

    let missing = |what: &str, error: wayland_client::globals::BindError| format!("the compositor offers no {what}: {error}");
    let compositor = CompositorState::bind(&globals, &handle).map_err(|error| missing("wl_compositor", error))?;
    let layer_shell = LayerShell::bind(&globals, &handle).map_err(|error| missing("layer shell", error))?;
    let shm = Shm::bind(&globals, &handle).map_err(|error| missing("wl_shm", error))?;
    let pool = SlotPool::new(1, &shm).map_err(|error| format!("could not create a shared memory pool: {error}"))?;

    let mut state = State {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &handle),
        shm,
        closed: false,
    };
    // the outputs' positions arrive in the first round of events
    queue
        .roundtrip(&mut state)
        .map_err(|error| format!("the compositor did not answer: {error}"))?;

    let overlay = Overlay {
        queue,
        handle,
        state,
        compositor,
        layer_shell,
        pool,
        shown: None,
    };
    let (requests, received) = mpsc::channel();
    std::thread::Builder::new()
        .name("overlay-layer".to_owned())
        .spawn(move || overlay.run(&received))
        .map_err(|error| format!("could not start the overlay thread: {error}"))?;
    Ok(requests)
}

struct Shown {
    layer: LayerSurface,
    output: wl_output::WlOutput,
    /// Held until the next frame replaces it, so the compositor never reads a freed buffer.
    _buffer: Buffer,
}

struct Overlay {
    queue: EventQueue<State>,
    handle: QueueHandle<State>,
    state: State,
    compositor: CompositorState,
    layer_shell: LayerShell,
    pool: SlotPool,
    shown: Option<Shown>,
}

impl Overlay {
    fn run(mut self, requests: &Receiver<Request>) {
        while let Ok(first) = requests.recv() {
            // only the newest state matters, so a backlog of frames is skipped to the end
            match requests.try_iter().last().unwrap_or(first) {
                Request::Show(frame) => {
                    if let Err(error) = self.show(&frame) {
                        warn!("could not put the wheel on screen: {error}");
                    }
                }
                Request::Hide => {
                    self.shown = None;
                    let _ = self.queue.flush();
                }
            }
        }
    }

    fn show(&mut self, frame: &Frame) -> Result<(), String> {
        let pixels = std::fs::read(&frame.path).map_err(|error| format!("could not read {}: {error}", frame.path))?;
        let stride = frame.pixel_width * BYTES_PER_PIXEL;
        if pixels.len() < (stride * frame.pixel_height) as usize {
            return Err(format!("{} is shorter than a {}x{} frame", frame.path, frame.pixel_width, frame.pixel_height));
        }

        let (output, (output_x, output_y)) = self.output_at(frame.x, frame.y).ok_or("there is no output to show it on")?;
        if self.state.closed || self.shown.as_ref().is_some_and(|shown| shown.output != output) {
            self.shown = None;
        }
        let layer = match self.shown.take() {
            Some(shown) => shown.layer,
            None => self.create_layer(&output)?,
        };

        // margins from the output's corner, so panels and their exclusive zones are ignored
        layer.set_margin(frame.y - output_y, 0, 0, frame.x - output_x);
        layer.set_size(frame.width as u32, frame.height as u32);

        let (buffer, canvas) = self
            .pool
            .create_buffer(frame.pixel_width, frame.pixel_height, stride, wl_shm::Format::Argb8888)
            .map_err(|error| format!("could not get a frame buffer: {error}"))?;
        // premultiplied RGBA to the little-endian ARGB every compositor takes, which is BGRA
        for (to, from) in canvas.as_chunks_mut::<4>().0.iter_mut().zip(pixels.as_chunks::<4>().0) {
            *to = [from[2], from[1], from[0], from[3]];
        }

        let surface = layer.wl_surface();
        buffer
            .attach_to(surface)
            .map_err(|error| format!("could not attach the frame: {error}"))?;
        surface.damage_buffer(0, 0, frame.pixel_width, frame.pixel_height);
        layer.commit();
        self.shown = Some(Shown {
            layer,
            output,
            _buffer: buffer,
        });

        // also collects buffer releases, so the pool can reuse them
        self.queue
            .roundtrip(&mut self.state)
            .map(drop)
            .map_err(|error| format!("the compositor did not answer: {error}"))
    }

    fn create_layer(&mut self, output: &wl_output::WlOutput) -> Result<LayerSurface, String> {
        self.state.closed = false;
        let surface = self.compositor.create_surface(&self.handle);
        // nothing here may ever take a click from the app underneath
        let nowhere = Region::new(&self.compositor).map_err(|error| format!("could not create a region: {error}"))?;
        surface.set_input_region(Some(nowhere.wl_region()));

        let layer = self
            .layer_shell
            .create_layer_surface(&self.handle, surface, Layer::Overlay, Some(NAMESPACE), Some(output));
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(1, 1);
        layer.commit();
        // a layer surface takes no buffer until its first configure is acknowledged
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|error| format!("the compositor did not configure the overlay: {error}"))?;
        Ok(layer)
    }

    /// The output under the point, else the first one, with its logical corner.
    fn output_at(&self, x: i32, y: i32) -> Option<(wl_output::WlOutput, (i32, i32))> {
        let placed: Vec<_> = self
            .state
            .outputs
            .outputs()
            .filter_map(|output| {
                let info = self.state.outputs.info(&output)?;
                Some((output, info.logical_position?, info.logical_size?))
            })
            .collect();
        let inside = |&&(_, (left, top), (width, height)): &&(wl_output::WlOutput, (i32, i32), (i32, i32))| {
            (left..left + width).contains(&x) && (top..top + height).contains(&y)
        };

        placed
            .iter()
            .find(inside)
            .or(placed.first())
            .map(|(output, position, _)| (output.clone(), *position))
    }
}

struct State {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    /// KWin closes a layer surface whose output went away; the next frame makes a new one.
    closed: bool,
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}

    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed = true;
    }

    // sctk acknowledges every configure itself, and the frame decides the size anyway
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {}
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![OutputState];
}

delegate_compositor!(State);
delegate_output!(State);
delegate_shm!(State);
delegate_layer!(State);
delegate_registry!(State);
