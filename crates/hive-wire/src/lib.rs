//! Shared Hive JSON contracts. No transport, key material management, or runtime required.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod device;
pub mod edge;
pub mod egress;
pub mod enrollment;
pub mod hitl;
pub mod relay;
