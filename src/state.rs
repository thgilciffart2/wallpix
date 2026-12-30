use crate::{
    cache::{atomic, xdg},
    render::Options,
};
use anyhow::{Context, Result};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

fn default_version() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Entry {
    Set {
        path: String,
        #[serde(flatten)]
        options: Options,
    },
    Clear {
        color: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub outputs: BTreeMap<String, Entry>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: default_version(),
            outputs: BTreeMap::new(),
        }
    }
}

impl State {
    pub fn file() -> Result<PathBuf> {
        Ok(xdg("STATE", ".local/state")?.join("wallpix/state.json"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data).context("invalid state file")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::file()?)
    }

    pub fn entry_for(&self, output: &str) -> Option<&Entry> {
        self.outputs.get(output).or_else(|| self.outputs.get("all"))
    }

    pub fn record_at(path: &Path, output: &str, entry: Entry) -> Result<()> {
        fs::create_dir_all(path.parent().context("missing parent")?)?;
        let lock = fs::File::options()
            .create(true)
            .append(true)
            .open(path.with_extension("lock"))?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let mut state = Self::load_from(path).unwrap_or_default();
        if output == "all" {
            state.outputs.clear();
            state.outputs.insert("all".into(), entry);
        } else {
            state.outputs.insert(output.into(), entry);
        }
        atomic(path, &[&serde_json::to_vec_pretty(&state)?])
    }

    pub fn record(output: &str, entry: Entry) -> Result<()> {
        Self::record_at(&Self::file()?, output, entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Mode;

    #[test]
    fn save_load_and_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wallpix/state.json");

        // Missing file loads as empty state.
        let empty = State::load_from(&file).unwrap();
        assert_eq!(empty.version, 1);
        assert!(empty.outputs.is_empty());

        let all_entry = Entry::Set {
            path: "/wallpapers/a.png".into(),
            options: Options {
                mode: Mode::Fit,
                color: "#112233".into(),
                use_crops: false,
                ..Default::default()
            },
        };
        State::record_at(&file, "all", all_entry.clone()).unwrap();
        let s = State::load_from(&file).unwrap();
        assert_eq!(s.entry_for("DP-1"), Some(&all_entry));
        assert_eq!(s.entry_for("HDMI-A-1"), Some(&all_entry));

        let clear_entry = Entry::Clear {
            color: "#1a1b26".into(),
        };
        State::record_at(&file, "DP-1", clear_entry.clone()).unwrap();
        let s = State::load_from(&file).unwrap();
        assert_eq!(s.entry_for("DP-1"), Some(&clear_entry));
        assert_eq!(s.entry_for("HDMI-A-1"), Some(&all_entry));

        // Recording "all" replaces per-output overrides.
        let new_all = Entry::Clear {
            color: "#000000".into(),
        };
        State::record_at(&file, "all", new_all.clone()).unwrap();
        let s = State::load_from(&file).unwrap();
        assert_eq!(s.outputs.len(), 1);
        assert_eq!(s.entry_for("DP-1"), Some(&new_all));
    }
}
