//! Logic tests for the actual Android launcher modules; only logging is stubbed.
#![allow(dead_code, unused_variables)]

pub mod logfile {
    pub struct Log;
}

#[macro_export]
macro_rules! wlog {
    ($($arg:tt)*) => {{}};
}

#[path = "../../src/launcher/icons.rs"]
pub mod icons;
#[path = "../../src/launcher/library.rs"]
pub mod library;
#[path = "../../src/launcher/logview.rs"]
pub mod logview;
#[path = "../../src/launcher/prefs.rs"]
pub mod prefs;
#[path = "../../src/launcher/theme.rs"]
pub mod theme;
