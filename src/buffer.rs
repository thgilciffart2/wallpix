use crate::{crop::Size, output::Display};
use anyhow::Result;
use rustix::fs::{MemfdFlags, memfd_create};
use std::{fs::File, io::Write, os::fd::AsFd};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_shm::{Format, WlShm},
    },
};

pub fn create(
    shm: &WlShm,
    q: &QueueHandle<Display>,
    [w, h]: Size,
    frame: &[u8],
) -> Result<WlBuffer> {
    let mut file = File::from(memfd_create(c"wallpix", MemfdFlags::CLOEXEC)?);
    file.write_all(frame)?;
    let pool = shm.create_pool(file.as_fd(), frame.len() as i32, q, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, 4 * w as i32, Format::Xrgb8888, q, ());
    pool.destroy();
    Ok(buffer)
}
impl Dispatch<WlBuffer, ()> for Display {
    fn event(
        _: &mut Self,
        b: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            b.destroy();
        }
    }
}
