//! The machine's own PR reviewer (burrow#1602, W2-F): what a look at a
//! PR's head is told ([`brief`]), its answer read whole or not at all
//! ([`answer`]), the lines a thread can go on ([`files`]), and what goes up
//! on the PR in Conary's reviewer protocol ([`post`]).
//!
//! It fails closed: an answer that can't be read, or a plan that can't be
//! made, posts nothing, never a clean word, so the flow asks again and
//! tells the owner of a head that stays unreviewed. Running the look and
//! posting the plan are the reviewer service's.

pub mod answer;
pub mod brief;
pub mod config;
pub mod files;
pub mod github;
pub mod post;
pub mod publish;
mod queue;
pub mod route;
pub mod service;
pub mod snapshot;
mod socket;
pub mod worker;
