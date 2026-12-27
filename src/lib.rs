//! Biblioteca central de **ShulkerSync**.
//!
//! Separa la lógica de dominio e I/O asíncrona (`manifest`, `launcher`, `sync`, `java`, `neoforge`,
//! `updater`, `servers_dat`, `options_txt`) de la capa gráfica síncrona (`ui`), comunicadas
//! exclusivamente mediante canales `mpsc` desde `main.rs`.

pub mod config;
pub mod diagnostics;
pub mod distant_horizons;
pub mod fs_util;
pub mod iris_properties;
pub mod java;
pub mod launcher;
pub mod manifest;
pub mod memory;
pub mod modloader;
pub mod neoforge;
pub mod options_txt;
pub mod ping;
pub mod servers_dat;
pub mod sync;
pub mod ui;
pub mod updater;
