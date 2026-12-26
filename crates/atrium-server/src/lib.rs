//! Shared server pieces: version reporting/update checks, component heartbeats
//! and the loopback guard used by local routes. The web UI bundle is embedded
//! only by `atrium-client`.

pub mod component_heartbeat;
pub mod guard;
pub mod preferences;
pub mod version;
