#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
// Same runtime as the CLI, with no console on desktop launch.
include!("main.rs");
