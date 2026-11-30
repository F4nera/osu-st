//! Shared types and Windows plumbing for osu!ST.
//!
//! The crate contains everything that both the manager and the gateway need:
//! profiles, configuration, certificate/hosts management and small helpers.

pub mod cert;
pub mod config;
pub mod elevate;
pub mod hosts;
pub mod i18n;
pub mod mirrors;
pub mod paths;
pub mod process;
pub mod profile;
pub mod secrets;
pub mod session;
pub mod shell;

pub use config::{AppConfig, DirectSettings};
pub use i18n::{tr, Lang};
pub use mirrors::{MirrorId, MirrorSettings};
pub use profile::{DisplayOverride, GatewayProfile, Profile, RemoteServer, Service};
