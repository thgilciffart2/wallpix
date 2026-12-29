use crate::{
    buffer,
    crop::{self, Size},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::BTreeMap;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1 as fractional, wp_fractional_scale_v1 as scale,
    },
    viewporter::client::{wp_viewport as viewport, wp_viewporter as viewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Output {
    #[serde(skip)]
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub logical: Size,
    pub scale: f64,
    pub aspect: String,
}
impl Output {
    pub fn size(&self) -> Size {
        [self.width, self.height]
    }
}

struct Surface {
    base: wl_surface::WlSurface,
    layer: layer::ZwlrLayerSurfaceV1,
    viewport: Option<viewport::WpViewport>,
    fractional: Option<scale::WpFractionalScaleV1>,
}
impl Drop for Surface {
    fn drop(&mut self) {
        if let Some(s) = &self.fractional {
            s.destroy();
        }
        if let Some(v) = &self.viewport {
            v.destroy();
        }
        self.layer.destroy();
        self.base.destroy();
    }
}
struct Monitor {
    output: wl_output::WlOutput,
    name: String,
    surface: Option<Surface>,
    logical: Size,
    integer: i32,
    preferred: Option<u32>,
}
impl Drop for Monitor {
    fn drop(&mut self) {
        self.surface.take();
        if self.output.version() >= 3 {
            self.output.release();
        }
    }
}
#[derive(Default)]
pub struct Display {
    monitors: BTreeMap<u32, Monitor>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<shell::ZwlrLayerShellV1>,
    fractional: Option<fractional::WpFractionalScaleManagerV1>,
    viewporter: Option<viewporter::WpViewporter>,
}

impl Display {
    pub fn init(&mut self, q: &QueueHandle<Self>) -> Result<()> {
        let compositor = self.compositor.as_ref().context("wl_compositor missing")?;
        let shell = self.shell.as_ref().context("wlr-layer-shell missing")?;
        ensure!(self.shm.is_some(), "wl_shm missing");
        for (&id, m) in &mut self.monitors {
            if m.surface.is_some() {
                continue;
            }
            let base = compositor.create_surface(q, ());
            let layer = shell.get_layer_surface(
                &base,
                Some(&m.output),
                shell::Layer::Background,
                "wallpix".into(),
                q,
                id,
            );
            use layer::Anchor as A;
            layer.set_anchor(A::Top | A::Bottom | A::Left | A::Right);
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            let empty = compositor.create_region(q, ());
            base.set_input_region(Some(&empty));
            empty.destroy();
            let (viewport, fractional) =
                if let (Some(v), Some(f)) = (&self.viewporter, &self.fractional) {
                    (
                        Some(v.get_viewport(&base, q, ())),
                        Some(f.get_fractional_scale(&base, q, id)),
                    )
                } else {
                    (None, None)
                };
            base.commit();
            m.surface = Some(Surface {
                base,
                layer,
                viewport,
                fractional,
            });
        }
        Ok(())
    }
    pub fn outputs(&self) -> Vec<Output> {
        self.monitors
            .iter()
            .filter_map(|(&id, m)| {
                if m.logical.contains(&0) {
                    return None;
                }
                let units = m.preferred.unwrap_or(m.integer as u32 * 120);
                let [width, height] = m
                    .logical
                    .map(|d| ((d as u64 * units as u64 + 60) / 120) as u32);
                Some(Output {
                    id,
                    name: m.name.clone(),
                    width,
                    height,
                    logical: m.logical,
                    scale: units as f64 / 120.,
                    aspect: crop::aspect([width, height]),
                })
            })
            .collect()
    }
    pub fn attach(
        &self,
        q: &QueueHandle<Self>,
        output: &Output,
        frame: &buffer::FrameData,
    ) -> Result<()> {
        let m = self
            .monitors
            .get(&output.id)
            .context("output disappeared")?;
        let surface = m.surface.as_ref().context("no surface")?;
        let b = buffer::create(self.shm.as_ref().unwrap(), q, output.size(), frame)?;
        let [w, h] = m.logical.map(|d| d as i32);
        if let Some(v) = &surface.viewport {
            v.set_destination(w, h);
        } else if surface.base.version() >= 3 {
            surface.base.set_buffer_scale(m.integer);
        }
        let opaque = self.compositor.as_ref().unwrap().create_region(q, ());
        opaque.add(0, 0, w, h);
        surface.base.set_opaque_region(Some(&opaque));
        opaque.destroy();
        surface.base.attach(Some(&b), 0, 0);
        surface.base.damage(0, 0, w, h);
        surface.base.commit();
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Display {
    fn event(
        s: &mut Self,
        r: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        use wl_registry::Event::*;
        match event {
            Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => s.compositor = Some(r.bind(name, version.min(4), q, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, q, ())),
                "zwlr_layer_shell_v1" => s.shell = Some(r.bind(name, version.min(4), q, ())),
                "wp_viewporter" => s.viewporter = Some(r.bind(name, 1, q, ())),
                "wp_fractional_scale_manager_v1" => s.fractional = Some(r.bind(name, 1, q, ())),
                "wl_output" => {
                    s.monitors.insert(
                        name,
                        Monitor {
                            output: r.bind(name, version.min(4), q, name),
                            name: format!("output-{name}"),
                            surface: None,
                            logical: [0, 0],
                            integer: 1,
                            preferred: None,
                        },
                    );
                }
                _ => (),
            },
            GlobalRemove { name } => {
                s.monitors.remove(&name);
            }
            _ => (),
        }
    }
}
impl Dispatch<wl_output::WlOutput, u32> for Display {
    fn event(
        s: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(m) = s.monitors.get_mut(id) {
            match event {
                wl_output::Event::Name { name } => m.name = name,
                wl_output::Event::Scale { factor } => m.integer = factor.max(1),
                _ => (),
            }
        }
    }
}
impl Dispatch<scale::WpFractionalScaleV1, u32> for Display {
    fn event(
        s: &mut Self,
        _: &scale::WpFractionalScaleV1,
        event: scale::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let scale::Event::PreferredScale { scale } = event
            && let Some(m) = s.monitors.get_mut(id)
        {
            m.preferred = Some(scale);
        }
    }
}
impl Dispatch<layer::ZwlrLayerSurfaceV1, u32> for Display {
    fn event(
        s: &mut Self,
        l: &layer::ZwlrLayerSurfaceV1,
        event: layer::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } => {
                if let Some(m) = s.monitors.get_mut(id) {
                    l.ack_configure(serial);
                    m.logical = [width, height];
                }
            }
            layer::Event::Closed => {
                s.monitors.remove(id);
            }
            _ => (),
        }
    }
}

delegate_noop!(Display: ignore wl_compositor::WlCompositor);
delegate_noop!(Display: ignore wl_surface::WlSurface);
delegate_noop!(Display: ignore wl_region::WlRegion);
delegate_noop!(Display: ignore wl_shm::WlShm);
delegate_noop!(Display: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Display: ignore shell::ZwlrLayerShellV1);
delegate_noop!(Display: ignore fractional::WpFractionalScaleManagerV1);
delegate_noop!(Display: ignore viewporter::WpViewporter);
delegate_noop!(Display: ignore viewport::WpViewport);
