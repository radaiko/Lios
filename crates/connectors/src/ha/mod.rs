//! Home Assistant: the shared transport and the roles that map its entities to the car
//! and solar kinds. Which entity fills a role is configuration, never code.

mod client;
mod map;

pub use client::{states, EntityState, HaEndpoint, StatRow, StatisticsSession};
pub use map::{
    day_start, has_car, has_solar, read, role, to_kwh, Mapping, ReadOptions, Role, Section, Values,
    ROLES,
};
