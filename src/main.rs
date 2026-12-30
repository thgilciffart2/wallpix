mod buffer;
mod cache;
mod cli;
mod colour;
mod crop;
mod daemon;
mod decode;
mod ipc;
mod jobs;
mod output;
mod render;
mod state;

#[cfg(target_env = "gnu")]
fn tune_allocator() {
    // Cap glibc malloc arenas and force allocations >= 128 KB onto mmap() so large
    // decoded images/frames are immediately munmap()'d back to the OS on drop.
    // SAFETY: mallopt is safe to call at startup before spawning any threads.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_env = "gnu")]
    tune_allocator();
    cli::run()
}
