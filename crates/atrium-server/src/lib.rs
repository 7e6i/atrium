//! Shared server pieces used by every Atrium role: the embedded web bundle,
//! version reporting/update checks, and the loopback guard that protects
//! trusted-local routes.

pub mod assets;
pub mod component_heartbeat;
pub mod guard;
pub mod version;
