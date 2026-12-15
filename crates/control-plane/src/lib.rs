//! Embedded HTTP Control Plane, Telemetry API, Media Delivery, and Modern UI.

pub mod auth;
pub mod server;
pub mod state;

pub use auth::{AuthFile, AuthStore, UserEntry};
pub use server::{handle_http_conn, run_http_control_plane, run_http_control_plane_with_listener, PANEL_HTML};
pub use state::{ControlPlaneState, NginxControlConfig, StreamAcl};
