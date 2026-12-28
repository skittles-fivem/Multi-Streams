//! Whole downloads from a server that misbehaves, each with a manager that checks after every step
//! that all counts add up.
//!
//! The networks are only names here: every connection goes to 127.0.0.1. Nothing in these shows that
//! a socket really stays on its network, that TLS works or that a proxy does. `real.rs` alone goes
//! over the app's own connector.
mod integrity;
mod links;
mod networks;
mod origin;
mod probe;
mod races;
mod real;
mod rig;
mod streams;
