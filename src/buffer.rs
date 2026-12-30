use crate::{crop::Size, output::Display};
use anyhow::{Result, bail, ensure};
use rustix::fs::{MemfdFlags, memfd_create};
use std::{fs::File, io::Write, os::fd::AsFd, os::unix::fs::FileExt, sync::Arc};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_shm::{Format, WlShm},
    },
};

pub enum FrameData {
    Empty,
    Owned(Arc<Vec<u8>>),
    Solid([u8; 3]),
    /// Verified on-disk cache file whose XRGB8888 pixels begin at `offset`.
    File {
        file: File,
        offset: i32,
        pool_size: i32,
        writable: bool,
    },
}

impl FrameData {
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Empty | Self::Solid(_) | Self::File { .. } => 0,
        }
    }
}

pub fn create(
    shm: &WlShm,
    q: &QueueHandle<Display>,
    [w, h]: Size,
    frame: &FrameData,
) -> Result<WlBuffer> {
    match frame {
        FrameData::Owned(bytes) => {
            let mut file = File::from(memfd_create(c"wallpix", MemfdFlags::CLOEXEC)?);
            file.write_all(bytes)?;
            let pool = shm.create_pool(file.as_fd(), i32::try_from(bytes.len())?, q, ());
            let buffer =
                pool.create_buffer(0, w as i32, h as i32, 4 * w as i32, Format::Xrgb8888, q, ());
            pool.destroy();
            Ok(buffer)
        }
        FrameData::Solid([r, g, b]) => {
            let pixel = [*b, *g, *r, 255];
            let total = w as usize * h as usize * 4;
            let mut mem = File::from(memfd_create(c"wallpix", MemfdFlags::CLOEXEC)?);
            let mut chunk = [0u8; 32768];
            for px in chunk.as_chunks_mut::<4>().0 {
                *px = pixel;
            }
            let mut remaining = total;
            while remaining > 0 {
                let want = chunk.len().min(remaining);
                mem.write_all(&chunk[..want])?;
                remaining -= want;
            }
            let pool = shm.create_pool(mem.as_fd(), i32::try_from(total)?, q, ());
            let buffer =
                pool.create_buffer(0, w as i32, h as i32, 4 * w as i32, Format::Xrgb8888, q, ());
            pool.destroy();
            Ok(buffer)
        }
        FrameData::File {
            file,
            offset,
            pool_size,
            writable,
        } => {
            if *writable {
                let pool = shm.create_pool(file.as_fd(), *pool_size, q, ());
                let buffer = pool.create_buffer(
                    *offset,
                    w as i32,
                    h as i32,
                    4 * w as i32,
                    Format::Xrgb8888,
                    q,
                    (),
                );
                pool.destroy();
                return Ok(buffer);
            }
            // Fallback for read-only cache mounts: stream into memfd via 32 KB stack buffer (0 heap).
            let pixel_len = (*pool_size - *offset) as usize;
            let mut mem = File::from(memfd_create(c"wallpix", MemfdFlags::CLOEXEC)?);
            let mut buf = [0u8; 32768];
            let mut pos = *offset as u64;
            let mut remaining = pixel_len;
            while remaining > 0 {
                let want = buf.len().min(remaining);
                let n = file.read_at(&mut buf[..want], pos)?;
                ensure!(n > 0, "unexpected EOF reading cached frame");
                mem.write_all(&buf[..n])?;
                pos += n as u64;
                remaining -= n;
            }
            let pool = shm.create_pool(mem.as_fd(), i32::try_from(pixel_len)?, q, ());
            let buffer =
                pool.create_buffer(0, w as i32, h as i32, 4 * w as i32, Format::Xrgb8888, q, ());
            pool.destroy();
            Ok(buffer)
        }
        FrameData::Empty => bail!("empty frame buffer"),
    }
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
