//! Domain logic for salvajocs: manifest, scanning, storage, backup and restore.

pub mod backup;
pub mod changes;
pub mod config;
pub mod crossbuild;
pub mod custom_games;
mod fsutil;
pub mod instance;
pub mod launcher;
pub mod layout;
pub mod manifest;
pub mod prefix;
pub mod registry;
pub mod restore;
pub mod retention;
pub mod scan;
pub mod secret;
pub mod selection;
pub mod slug;
pub mod stats;
pub mod storage;
pub mod sync;
pub mod update;
pub mod uplink;
