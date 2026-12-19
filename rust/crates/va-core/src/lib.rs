//! Pure offline core logic for Voice Assistant (zero OS/model/network dependencies).

pub mod app_names;
pub mod audit;
pub mod compound;
pub mod contracts;
pub mod executor;
pub mod normalize;
pub mod pinyin;
pub mod plugins;
pub mod profile;
pub mod session;

pub const CRATE_NAME: &str = "va-core";
