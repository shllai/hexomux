//! Golden binary fixtures, standalone Wire Protocol v1 mock server, and smoke decoder client.

pub mod client;
pub mod fixtures;
pub mod server;
pub mod synthetic;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
