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

fn main() -> anyhow::Result<()> {
    cli::run()
}
