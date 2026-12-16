//! Linux stand-in for the Velopack updater (`velopack` is a Windows-only dependency). It has the names and
//! shapes installer.rs uses, so that file reads the same on both systems. Velopack packs only Windows
//! installs: `UpdateManager::new` always refuses, so installer.rs takes its "not installed by Velopack"
//! path (no update is looked for, nothing is applied, the start-up hooks never run).
#![allow(non_snake_case)]

use std::fmt;

#[derive(Debug, Clone)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Default)]
pub struct Asset {
    pub Version: String,
    pub Size: u64,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub TargetFullRelease: Asset,
    pub DeltasToTarget: Vec<Asset>,
    pub BaseRelease: Option<Asset>,
}

#[derive(Debug, Clone)]
pub enum UpdateCheck {
    RemoteIsEmpty,
    NoUpdateAvailable,
    UpdateAvailable(Box<UpdateInfo>),
}

pub mod sources {
    #[derive(Debug, Clone)]
    pub struct GithubSource;

    impl GithubSource {
        pub fn new(_repo: &str, _token: Option<String>, _prerelease: bool) -> Self {
            GithubSource
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateManager;

impl UpdateManager {
    pub fn new<S>(_source: S, _options: Option<()>, _locator: Option<()>) -> Result<Self, Error> {
        Err(Error("Velopack installs only on Windows".into()))
    }

    pub fn get_update_pending_restart(&self) -> Option<Asset> {
        None
    }

    pub fn get_current_version_as_string(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    pub fn check_for_updates(&self) -> Result<UpdateCheck, Error> {
        Ok(UpdateCheck::NoUpdateAvailable)
    }

    pub fn download_updates(&self, _info: &UpdateInfo, _progress: Option<std::sync::mpsc::Sender<i16>>) -> Result<(), Error> {
        Err(Error("Velopack installs only on Windows".into()))
    }

    pub fn wait_exit_then_apply_updates(&self, _asset: &Asset, _silent: bool, _restart: bool, _args: Vec<String>) -> Result<(), Error> {
        Err(Error("Velopack installs only on Windows".into()))
    }
}

/// The start-up hooks of Velopack's install, update and uninstall; they never run off Windows.
pub struct VelopackApp;

impl VelopackApp {
    pub fn build() -> Self {
        VelopackApp
    }

    pub fn set_auto_apply_on_startup(self, _on: bool) -> Self {
        self
    }

    pub fn on_after_install_fast_callback<F: FnOnce(String)>(self, _f: F) -> Self {
        self
    }

    pub fn on_after_update_fast_callback<F: FnOnce(String)>(self, _f: F) -> Self {
        self
    }

    pub fn on_before_uninstall_fast_callback<F: FnOnce(String)>(self, _f: F) -> Self {
        self
    }

    pub fn run(self) {}
}
