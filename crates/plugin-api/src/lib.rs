//! Versioned, credential-free profile metadata shared by hosts and CLIs.
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

mod profiles;

pub use profiles::detect_kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Llm,
    Comfyui,
}

impl Kind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Llm => "runpod.llm",
            Self::Comfyui => "runpod.comfyui",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Llm => "LLM Profile",
            Self::Comfyui => "ComfyUI Profile",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub engine: String,
    pub pod_name: Option<String>,
    pub volume_name: Option<String>,
    pub gpu: Option<String>,
    pub location: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Catalog {
    pub protocol: u32,
    pub plugin: String,
    pub active: Option<String>,
    pub profiles: Vec<Profile>,
}

pub fn catalog(root: &Path, kind: Kind) -> io::Result<Catalog> {
    let profiles = profiles::discover(root, kind)?;
    Ok(Catalog {
        protocol: 1,
        plugin: kind.id().into(),
        active: profiles::active(root, &profiles),
        profiles,
    })
}
