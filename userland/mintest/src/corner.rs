//! `mintest corner`: a client whose corner radius or padding does not fit its surface keeps its
//! connection (cosmic_corner_radius_manager_v1).
//!
//! Each case has a connection of its own, shows a surface the values fit, then commits values (or a
//! size) that no longer fit. The case passes if the compositor still draws the surface afterwards:
//! a frame callback for that commit arrives, and one for a commit after it. The surfaces are translucent
//! with a blur region, so the values also reach the code that draws the blur.
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use cosmic_protocols::corner_radius::v1::client::{
    cosmic_corner_radius_layer_v1, cosmic_corner_radius_manager_v1,
    cosmic_corner_radius_toplevel_v1,
};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1, ext_background_effect_surface_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const MAX_W: i32 = 200;
const MAX_H: i32 = 60;
/// For one answer of the compositor; an emulated guest is slow.
const WAIT: Duration = Duration::from_secs(60);

struct Case {
    name: &'static str,
    layer: bool,
    /// Second commit: size, radius of all corners, padding (top, right, bottom, left; layers only).
    size: (i32, i32),
    radius: u32,
    padding: Option<[i32; 4]>,
}

/// The first commit of every case is MAX_W x MAX_H with radius 20, which fits.
const CASES: &[Case] = &[
    Case {
        name: "layer-fits",
        layer: true,
        size: (MAX_W, MAX_H),
        radius: 30,
        padding: None,
    },
    Case {
        name: "layer-radius",
        layer: true,
        size: (MAX_W, MAX_H),
        radius: 31,
        padding: None,
    },
    Case {
        name: "layer-shrunk",
        layer: true,
        size: (MAX_W, 10),
        radius: 20,
        padding: None,
    },
    Case {
        name: "layer-padded-radius",
        layer: true,
        size: (MAX_W, MAX_H),
        radius: 20,
        padding: Some([30, 0, 0, 0]),
    },
    Case {
        name: "layer-padding",
        layer: true,
        size: (MAX_W, MAX_H),
        radius: 20,
        padding: Some([80, 300, 80, 300]),
    },
    Case {
        name: "window-fits",
        layer: false,
        size: (MAX_W, MAX_H),
        radius: 30,
        padding: None,
    },
    Case {
        name: "window-radius",
        layer: false,
        size: (MAX_W, MAX_H),
        radius: 1000,
        padding: None,
    },
    Case {
        name: "window-shrunk",
        layer: false,
        size: (MAX_W, 10),
        radius: 20,
        padding: None,
    },
];

#[derive(Default)]
struct St {
    configured: bool,
    closed: bool,
    frames: u32,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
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

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for St {
    fn event(
        _: &mut Self,
        base: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for St {
    fn event(
        st: &mut Self,
        xdg: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xdg.ack_configure(serial);
            st.configured = true;
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for St {
    fn event(
        st: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                st.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => st.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for St {
    fn event(
        st: &mut Self,
        _: &wl_callback::WlCallback,
        ev: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = ev {
            st.frames += 1;
        }
    }
}

delegate_noop!(St: wl_compositor::WlCompositor);
delegate_noop!(St: wl_region::WlRegion);
delegate_noop!(St: wl_shm_pool::WlShmPool);
delegate_noop!(St: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(St: cosmic_corner_radius_manager_v1::CosmicCornerRadiusManagerV1);
delegate_noop!(St: cosmic_corner_radius_layer_v1::CosmicCornerRadiusLayerV1);
delegate_noop!(St: cosmic_corner_radius_toplevel_v1::CosmicCornerRadiusToplevelV1);
delegate_noop!(St: ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1);
delegate_noop!(St: ignore ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1);
delegate_noop!(St: ignore wl_shm::WlShm);
delegate_noop!(St: ignore wl_buffer::WlBuffer);
delegate_noop!(St: ignore wl_surface::WlSurface);
delegate_noop!(St: ignore xdg_toplevel::XdgToplevel);

/// Dispatches events until `done` holds. An error is the end of the connection or the timeout.
fn wait(
    conn: &Connection,
    q: &mut EventQueue<St>,
    st: &mut St,
    what: &str,
    done: impl Fn(&St) -> bool,
) -> Result<(), String> {
    let lost = |e: String| match conn.protocol_error() {
        Some(p) => format!(
            "{what}: connection ended by the compositor: error {} on {}",
            p.code, p.object_interface
        ),
        None => format!("{what}: connection lost: {e}"),
    };
    let deadline = Instant::now() + WAIT;
    loop {
        q.dispatch_pending(st).map_err(|e| lost(e.to_string()))?;
        if done(st) {
            return Ok(());
        }
        // A failed flush still leaves the compositor's last words to read.
        let _ = q.flush();
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("{what}: no answer in {} s", WAIT.as_secs()));
        }
        if st.closed {
            return Err(format!("{what}: surface closed by the compositor"));
        }
        if let Some(guard) = q.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pfd, 1, (deadline - now).as_millis().max(1) as i32) } > 0 {
                guard.read().map_err(|e| lost(e.to_string()))?;
            }
        }
    }
}

fn shm_file() -> std::io::Result<File> {
    use std::io::Write;
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let path = format!("{dir}/mintest-{}", std::process::id());
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    f.write_all(&[0x20, 0x40, 0x60, 0x80].repeat((MAX_W * MAX_H) as usize))?;
    Ok(f)
}

enum Role {
    Layer(
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        cosmic_corner_radius_layer_v1::CosmicCornerRadiusLayerV1,
    ),
    Window(
        xdg_surface::XdgSurface,
        cosmic_corner_radius_toplevel_v1::CosmicCornerRadiusToplevelV1,
    ),
}

/// Ok(Err) is a failed case, Err a session the test cannot run in.
fn run(case: &Case) -> Result<Result<(), String>, String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("no compositor: {e}"))?;
    let (globals, mut q) =
        registry_queue_init::<St>(&conn).map_err(|e| format!("registry: {e}"))?;
    let qh = q.handle();
    let mut st = St::default();
    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 4..=4, ())
        .map_err(|e| format!("wl_compositor: {e}"))?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("wl_shm: {e}"))?;
    let corners: cosmic_corner_radius_manager_v1::CosmicCornerRadiusManagerV1 = globals
        .bind(&qh, 2..=2, ())
        .map_err(|e| format!("cosmic_corner_radius_manager_v1 >= 2: {e}"))?;
    let blur: Option<ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let file = shm_file().map_err(|e| format!("shm file: {e}"))?;
    let pool = shm.create_pool(file.as_fd(), MAX_W * MAX_H * 4, &qh, ());

    let surface = compositor.create_surface(&qh, ());
    let role = if case.layer {
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
            .bind(&qh, 1..=4, ())
            .map_err(|e| format!("zwlr_layer_shell_v1: {e}"))?;
        let layer = shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Top,
            "mintest".into(),
            &qh,
            (),
        );
        layer.set_size(MAX_W as u32, MAX_H as u32);
        let radius = corners.get_corner_radius_layer(&layer, &qh, ());
        Role::Layer(layer, radius)
    } else {
        let wm: xdg_wm_base::XdgWmBase = globals
            .bind(&qh, 1..=2, ())
            .map_err(|e| format!("xdg_wm_base: {e}"))?;
        let xdg = wm.get_xdg_surface(&surface, &qh, ());
        let top = xdg.get_toplevel(&qh, ());
        top.set_title("mintest corner".into());
        top.set_app_id("mintest".into());
        let radius = corners.get_corner_radius_surface(&xdg, &qh, ());
        Role::Window(xdg, radius)
    };
    if let Some(blur) = &blur {
        let region = compositor.create_region(&qh, ());
        region.add(0, 0, MAX_W, MAX_H);
        blur.get_background_effect(&surface, &qh, ())
            .set_blur_region(Some(&region));
    }
    surface.commit();
    if let Err(e) = wait(&conn, &mut q, &mut st, "first configure", |s| s.configured) {
        return Ok(Err(e));
    }

    let mut show = |what: &str, (w, h): (i32, i32), r: u32, padding: Option<[i32; 4]>| {
        match &role {
            Role::Layer(layer, radius) => {
                layer.set_size(w as u32, h as u32);
                radius.set_radius(r, r, r, r);
                if let Some([top, right, bottom, left]) = padding {
                    radius.set_padding(top, right, bottom, left);
                }
            }
            Role::Window(xdg, radius) => {
                xdg.set_window_geometry(0, 0, w, h);
                radius.set_radius(r, r, r, r);
            }
        }
        let buffer = pool.create_buffer(0, w, h, MAX_W * 4, wl_shm::Format::Argb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.frame(&qh, ());
        surface.commit();
        let want = st.frames + 1;
        wait(&conn, &mut q, &mut st, what, |s| s.frames >= want)
    };
    Ok(show("values that fit", (MAX_W, MAX_H), 20, None)
        .and_then(|()| show("changed values", case.size, case.radius, case.padding))
        // Once more: a compositor that ended the connection while drawing does not answer this.
        .and_then(|()| show("values that fit again", (MAX_W, MAX_H), 20, Some([0; 4]))))
}

pub fn main() -> ! {
    let mut failed = 0;
    for case in CASES {
        match run(case) {
            Ok(Ok(())) => println!("mintest: corner {} ok", case.name),
            Ok(Err(e)) => {
                failed += 1;
                println!("mintest: corner {} FAIL {e}", case.name);
            }
            Err(e) => {
                println!("mintest: SETUP {e}");
                std::process::exit(2)
            }
        }
    }
    println!(
        "mintest: corner {} ({} of {} cases failed)",
        if failed == 0 { "PASS" } else { "FAIL" },
        failed,
        CASES.len()
    );
    std::process::exit((failed != 0) as i32)
}
