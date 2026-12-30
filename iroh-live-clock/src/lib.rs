//! A shared session clock over iroh: each follower measures its offset to a time reference.
#![doc = include_str!("../README.md")]

mod clock;
mod error;
mod estimate;
mod follower;
mod server;
mod time;
mod wire;

#[cfg(test)]
mod tests;

pub use self::{
    clock::SharedClock,
    error::ClockError,
    estimate::{Estimator, Sample},
    follower::{ClockFollower, DEFAULT_INTERVAL, FollowerConfig},
    server::ClockServer,
    time::{LocalClock, LocalTime, Offset, SharedTime, SystemClock},
    wire::ALPN,
};
